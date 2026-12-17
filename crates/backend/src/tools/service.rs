//! Tool registry + execution service.

use std::sync::Arc;

use async_trait::async_trait;
use boarddo_shared::v2::{
    CreateToolRequest, CustomTool, CustomToolVersion, GrantDecision, OWNER_PRINCIPAL, ToolAction,
    ToolAuditEntry, ToolExecutionRecord, ToolOrigin, ToolVersionStatus, decide_grant, role_allows,
    validate_principal,
};
use chrono::Utc;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::storage::{RunClaim, RunReservation, Storage};

use super::builder::{self, BuildOutcome, ToolRepairer};
use super::sandbox;

/// Tool operation error; the API maps the kind to an HTTP status.
#[derive(Debug, Clone)]
pub enum ToolError {
    NotFound(String),
    Conflict(String),
    Invalid(String),
    /// The code did not pass its checks / tests; `details` has the build report.
    BuildFailed {
        message: String,
        details: Value,
    },
    Internal(String),
    /// The principal is not allowed to run this tool.
    Forbidden(String),
    /// A grant budget does not allow the run.
    Exhausted(String),
    /// The tool exists but has no runnable (ACTIVE) version.
    VersionMissing(String),
}

impl ToolError {
    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(m)
            | Self::Conflict(m)
            | Self::Invalid(m)
            | Self::Internal(m)
            | Self::Forbidden(m)
            | Self::Exhausted(m)
            | Self::VersionMissing(m) => m,
            Self::BuildFailed { message, .. } => message,
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BuildFailed { message, .. } => write!(f, "TOOL_BUILD_FAILED: {message}"),
            other => f.write_str(other.message()),
        }
    }
}

impl From<ToolError> for String {
    fn from(e: ToolError) -> Self {
        e.to_string()
    }
}

const MAX_IDEMPOTENCY_KEY_LEN: usize = 256;

/// Who runs a tool and under which idempotency key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunContext {
    pub principal: String,
    /// Same key + principal never executes twice.
    pub idempotency_key: Option<String>,
}

impl RunContext {
    pub fn owner() -> Self {
        Self::new(OWNER_PRINCIPAL, None)
    }

    pub fn new(principal: impl Into<String>, idempotency_key: Option<String>) -> Self {
        Self {
            principal: principal.into(),
            idempotency_key,
        }
    }
}

enum Admission {
    Reserved(Uuid),
    /// The key already finished; this is its stored response.
    Replay(Value),
}

fn internal(e: impl std::fmt::Display) -> ToolError {
    ToolError::Internal(e.to_string())
}

#[derive(Clone)]
pub struct ToolService {
    storage: Storage,
}

impl ToolService {
    pub fn new(storage: Storage) -> Self {
        Self { storage }
    }

    pub async fn list(&self) -> Result<Vec<CustomTool>, String> {
        self.storage
            .list_custom_tools()
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn find(&self, query: &str, limit: u32) -> Result<Vec<CustomTool>, String> {
        self.storage
            .find_custom_tools(query, limit)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<CustomTool>, String> {
        self.storage
            .get_custom_tool(id)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn get_detail(&self, id: Uuid) -> Result<Value, ToolError> {
        let tool = self
            .get(id)
            .await
            .map_err(ToolError::Internal)?
            .ok_or_else(|| ToolError::NotFound("tool not found".to_string()))?;
        let versions = self
            .storage
            .list_custom_tool_versions(id)
            .await
            .map_err(internal)?;
        let executions = self
            .storage
            .list_custom_tool_executions(id, 50)
            .await
            .map_err(internal)?;
        Ok(json!({
            "tool": tool,
            "versions": versions,
            "executions": executions,
        }))
    }

    pub async fn create_tool(
        &self,
        req: CreateToolRequest,
        created_by: &str,
        origin: ToolOrigin,
    ) -> Result<Value, ToolError> {
        self.create_tool_with(req, created_by, origin, None).await
    }

    /// Create, letting `repairer` fix code that fails its checks or tests.
    pub async fn create_tool_with(
        &self,
        req: CreateToolRequest,
        created_by: &str,
        origin: ToolOrigin,
        repairer: Option<&dyn ToolRepairer>,
    ) -> Result<Value, ToolError> {
        super::security::validate_name(&req.name).map_err(ToolError::Invalid)?;
        if self
            .storage
            .get_custom_tool_by_name(&req.name)
            .await
            .map_err(internal)?
            .is_some()
        {
            return Err(ToolError::Conflict(format!(
                "tool `{}` already exists",
                req.name
            )));
        }

        let outcome = builder::build_with_repairer(req.code.clone(), &req, repairer)
            .await
            .map_err(ToolError::Invalid)?;
        if !outcome.activated {
            return Err(ToolError::BuildFailed {
                message: outcome
                    .failure
                    .clone()
                    .unwrap_or_else(|| "validation failed".into()),
                details: build_report(&outcome),
            });
        }

        let now = Utc::now();
        let tool_id = Uuid::now_v7();
        let ver = builder::version_from_build(tool_id, 1, &req, &outcome);

        let tool = CustomTool {
            id: tool_id,
            name: req.name.clone(),
            description: req.description.clone(),
            language: boarddo_shared::v2::ToolLanguage::Python,
            origin,
            created_by: created_by.into(),
            active_version_id: Some(ver.id),
            tags: req.tags.clone(),
            execution_stats: Default::default(),
            created_at: now,
            updated_at: now,
        };

        self.storage
            .insert_custom_tool(&tool)
            .await
            .map_err(internal)?;
        self.storage
            .insert_custom_tool_version(&ver)
            .await
            .map_err(internal)?;
        self.audit(
            &tool,
            created_by,
            "create",
            Some(ver.version),
            json!({
                "origin": tool.origin,
                "permissions": ver.permissions,
            }),
        )
        .await?;

        Ok(json!({
            "tool": tool,
            "version": ver,
            "build": outcome_summary(&outcome),
        }))
    }

    pub async fn update_tool(
        &self,
        name_or_id: &str,
        req: CreateToolRequest,
        actor: &str,
    ) -> Result<Value, ToolError> {
        self.update_tool_with(name_or_id, req, actor, None).await
    }

    pub async fn update_tool_with(
        &self,
        name_or_id: &str,
        mut req: CreateToolRequest,
        actor: &str,
        repairer: Option<&dyn ToolRepairer>,
    ) -> Result<Value, ToolError> {
        let tool = self.resolve_tool(name_or_id).await?;
        if tool.origin == ToolOrigin::System {
            return Err(ToolError::Invalid("cannot modify SYSTEM tool".into()));
        }
        self.authorize_manage(&tool, actor, ToolAction::Edit)
            .await?;
        // The name is the identity; a new version keeps it.
        req.name = tool.name.clone();

        let prev_active = self
            .storage
            .get_active_custom_tool_version(&tool)
            .await
            .map_err(internal)?;

        let version_num = self
            .storage
            .next_custom_tool_version(tool.id)
            .await
            .map_err(internal)?;

        let outcome = builder::build_with_repairer(req.code.clone(), &req, repairer)
            .await
            .map_err(ToolError::Invalid)?;
        let mut ver = builder::version_from_build(tool.id, version_num, &req, &outcome);

        if outcome.activated {
            self.storage
                .demote_active_versions(tool.id)
                .await
                .map_err(internal)?;
            ver.status = ToolVersionStatus::Active;
        } else if prev_active.is_some() {
            // keep previous active — never replace working version with broken code
            ver.status = ToolVersionStatus::Failed;
        }

        self.storage
            .insert_custom_tool_version(&ver)
            .await
            .map_err(internal)?;

        let mut tool = tool;
        if outcome.activated {
            tool.active_version_id = Some(ver.id);
        }
        tool.updated_at = Utc::now();
        tool.description = req.description;
        self.storage
            .update_custom_tool_meta(&tool)
            .await
            .map_err(internal)?;

        let action = if outcome.activated {
            "update"
        } else {
            "update_failed"
        };
        self.audit(
            &tool,
            actor,
            action,
            Some(ver.version),
            json!({
                "status": ver.status,
                "permissions": ver.permissions,
                "failure": outcome.failure,
            }),
        )
        .await?;
        Ok(json!({
            "tool": tool,
            "version": ver,
            "build": outcome_summary(&outcome),
            "report": build_report(&outcome),
            "rolled_back": !outcome.activated,
        }))
    }

    /// Dry run in the sandbox: same permission and budget gate as a run,
    /// no execution record.
    pub async fn test_tool_as(
        &self,
        name_or_id: &str,
        input: Value,
        ctx: &RunContext,
    ) -> Result<Value, ToolError> {
        let (tool, ver) = self.resolve_active_version(name_or_id).await?;
        let run_id = match self.admit(&tool, &ver, ctx, "test").await? {
            Admission::Reserved(id) => id,
            Admission::Replay(v) => return Ok(v),
        };
        let result = sandbox::execute_python(
            &ver.source_code,
            input,
            &ver.permissions,
            &ver.runtime_config,
        )
        .await;
        let response = json!({
            "tool_id": tool.id,
            "version": ver.version,
            "result": sandbox_to_json(&result),
        });
        self.storage
            .finish_tool_run(run_id, None, result.duration_ms, &response, Utc::now())
            .await
            .map_err(internal)?;
        Ok(response)
    }

    #[cfg(test)]
    pub async fn run_tool(&self, name_or_id: &str, input: Value) -> Result<Value, ToolError> {
        self.run_tool_as(name_or_id, input, &RunContext::owner())
            .await
    }

    /// Runs the active version on behalf of `ctx.principal`. Non-owner callers
    /// need a live grant covering the version's permissions; the grant's daily
    /// budgets are reserved before execution. A repeated idempotency key never
    /// executes twice: a finished run returns its stored response, a run cut
    /// off by a crash is refused because its effect is unknown.
    pub async fn run_tool_as(
        &self,
        name_or_id: &str,
        input: Value,
        ctx: &RunContext,
    ) -> Result<Value, ToolError> {
        let (tool, ver) = self.resolve_active_version(name_or_id).await?;
        super::security::validate_requirements(&ver.requirements).map_err(ToolError::Invalid)?;
        let run_id = match self.admit(&tool, &ver, ctx, "run").await? {
            Admission::Reserved(id) => id,
            Admission::Replay(v) => return Ok(v),
        };

        let result = sandbox::execute_python(
            &ver.source_code,
            input.clone(),
            &ver.permissions,
            &ver.runtime_config,
        )
        .await;

        let exec_id = Uuid::now_v7();
        let response = if result.success {
            json!({
                "execution_id": exec_id,
                "tool_id": tool.id,
                "name": tool.name,
                "version": ver.version,
                "status": "success",
                "duration_ms": result.duration_ms,
                "output": result.output,
                "logs": result.logs,
            })
        } else {
            json!({
                "execution_id": exec_id,
                "tool_id": tool.id,
                "version": ver.version,
                "status": "failed",
                "error_type": result.error_type,
                "message": result.message,
                "traceback": result.traceback,
                "logs": result.logs,
            })
        };
        // The ledger first: once the code ran, a retry with the same key must
        // get this response back instead of executing again.
        self.storage
            .finish_tool_run(
                run_id,
                Some(exec_id),
                result.duration_ms,
                &response,
                Utc::now(),
            )
            .await
            .map_err(internal)?;

        let rec = ToolExecutionRecord {
            id: exec_id,
            tool_id: tool.id,
            version: ver.version,
            status: if result.success {
                "success".into()
            } else {
                "failed".into()
            },
            duration_ms: result.duration_ms,
            output: result.output.clone(),
            error_type: result.error_type.clone(),
            message: result.message.clone(),
            traceback: result.traceback.clone(),
            logs: result.logs.clone(),
            resource_usage: Map::from_iter([(
                "memory_mb".into(),
                json!(ver.runtime_config.memory_mb),
            )]),
            created_at: Utc::now(),
        };
        self.storage
            .insert_custom_tool_execution(&rec)
            .await
            .map_err(internal)?;
        self.storage
            .record_custom_tool_stats(
                tool.id,
                result.success,
                result.duration_ms,
                result.message.clone(),
            )
            .await
            .map_err(internal)?;

        Ok(response)
    }

    /// Permission check + ledger reservation shared by run and test.
    async fn admit(
        &self,
        tool: &CustomTool,
        ver: &CustomToolVersion,
        ctx: &RunContext,
        kind: &'static str,
    ) -> Result<Admission, ToolError> {
        validate_principal(&ctx.principal).map_err(ToolError::Invalid)?;
        if let Some(k) = &ctx.idempotency_key {
            if k.trim().is_empty() || k.chars().count() > MAX_IDEMPOTENCY_KEY_LEN {
                return Err(ToolError::Invalid(format!(
                    "idempotency_key must be 1..={MAX_IDEMPOTENCY_KEY_LEN} characters"
                )));
            }
        }
        let now = Utc::now();
        let grants = self
            .storage
            .list_tool_grants_for(tool.id, &ctx.principal)
            .await
            .map_err(internal)?;
        let (grant_id, max_runs, max_ms) =
            match decide_grant(&ctx.principal, &ver.permissions, tool.origin, &grants, now) {
                GrantDecision::Allowed => (None, None, None),
                GrantDecision::Granted(id) => {
                    let g = grants
                        .iter()
                        .find(|g| g.id == id)
                        .ok_or_else(|| internal("decided grant vanished"))?;
                    (Some(id), g.max_runs_per_day, g.max_duration_ms_per_day)
                }
                GrantDecision::Denied(why) => return Err(ToolError::Forbidden(why)),
            };
        let run_id = Uuid::now_v7();
        let claim = self
            .storage
            .reserve_tool_run(&RunReservation {
                id: run_id,
                tool_id: tool.id,
                principal: ctx.principal.clone(),
                grant_id,
                idempotency_key: ctx.idempotency_key.clone(),
                kind,
                reserved_ms: u64::from(ver.runtime_config.timeout_secs) * 1000,
                max_runs_per_day: max_runs,
                max_duration_ms_per_day: max_ms,
                now,
            })
            .await
            .map_err(internal)?;
        match claim {
            RunClaim::Reserved => Ok(Admission::Reserved(run_id)),
            RunClaim::Done(v) => Ok(Admission::Replay(v)),
            RunClaim::InFlight => Err(ToolError::Conflict(
                "a run with this idempotency_key is still executing".into(),
            )),
            RunClaim::Interrupted => Err(ToolError::Conflict(
                "a run with this idempotency_key was interrupted; its effect is unknown, \
                 check the tool's run ledger before retrying with a new key"
                    .into(),
            )),
            RunClaim::KeyReused => Err(ToolError::Conflict(
                "idempotency_key already used for another tool".into(),
            )),
            RunClaim::BudgetExceeded => Err(ToolError::Exhausted(format!(
                "daily budget of the grant for `{}` is exhausted",
                ctx.principal
            ))),
        }
    }

    pub async fn delete_tool(&self, name_or_id: &str, actor: &str) -> Result<Value, ToolError> {
        let tool = self.resolve_tool(name_or_id).await?;
        if tool.origin == ToolOrigin::System {
            return Err(ToolError::Invalid("cannot delete SYSTEM tool".into()));
        }
        self.authorize_manage(&tool, actor, ToolAction::Administer)
            .await?;
        self.storage
            .delete_custom_tool(tool.id)
            .await
            .map_err(internal)?;
        self.audit(&tool, actor, "delete", None, json!({})).await?;
        Ok(json!({ "deleted": tool.id }))
    }

    /// Who may change a tool: the owner, the tool's creator, or a principal
    /// holding a live grant whose role allows `action` (`editor` edits,
    /// `owner` also deletes and manages grants). Running needs no role here;
    /// it goes through [`decide_grant`].
    pub async fn authorize_manage(
        &self,
        tool: &CustomTool,
        actor: &str,
        action: ToolAction,
    ) -> Result<(), ToolError> {
        validate_principal(actor).map_err(ToolError::Invalid)?;
        if actor == OWNER_PRINCIPAL || tool.created_by == actor {
            return Ok(());
        }
        let now = Utc::now();
        let grants = self
            .storage
            .list_tool_grants_for(tool.id, actor)
            .await
            .map_err(internal)?;
        if grants
            .iter()
            .any(|g| g.is_live(now) && role_allows(&g.role, action))
        {
            return Ok(());
        }
        Err(ToolError::Forbidden(format!(
            "`{actor}` may not {} tool `{}`",
            match action {
                ToolAction::Edit => "modify",
                ToolAction::Administer => "administer",
            },
            tool.name
        )))
    }

    pub async fn audit(
        &self,
        tool: &CustomTool,
        actor: &str,
        action: &str,
        version: Option<u32>,
        summary: Value,
    ) -> Result<(), ToolError> {
        self.storage
            .insert_tool_audit(&ToolAuditEntry {
                id: Uuid::now_v7(),
                tool_id: tool.id,
                tool_name: tool.name.clone(),
                actor: actor.to_string(),
                action: action.to_string(),
                version,
                summary,
                at: Utc::now(),
            })
            .await
            .map_err(internal)
    }

    pub async fn resolve_tool(&self, name_or_id: &str) -> Result<CustomTool, ToolError> {
        if let Ok(id) = Uuid::parse_str(name_or_id) {
            if let Some(t) = self.get(id).await.map_err(ToolError::Internal)? {
                return Ok(t);
            }
        }
        self.storage
            .get_custom_tool_by_name(name_or_id)
            .await
            .map_err(internal)?
            .ok_or_else(|| ToolError::NotFound(format!("tool `{name_or_id}` not found")))
    }

    pub async fn resolve_active_version(
        &self,
        name_or_id: &str,
    ) -> Result<(CustomTool, CustomToolVersion), ToolError> {
        let tool = self.resolve_tool(name_or_id).await?;
        let ver = self
            .storage
            .get_active_custom_tool_version(&tool)
            .await
            .map_err(internal)?
            .ok_or_else(|| {
                ToolError::VersionMissing(format!("tool `{}` has no active version", tool.name))
            })?;
        if ver.status != ToolVersionStatus::Active {
            return Err(ToolError::VersionMissing(format!(
                "tool `{}` has no ACTIVE version",
                tool.name
            )));
        }
        Ok((tool, ver))
    }
}

/// What the build did, for the API and the UI.
fn build_report(outcome: &BuildOutcome) -> Value {
    let last = &outcome.last_sandbox;
    json!({
        "activated": outcome.activated,
        "failure": outcome.failure,
        "error_type": last.error_type,
        "message": last.message,
        "traceback": last.traceback,
        "logs": last.logs.chars().take(4000).collect::<String>(),
        "repairs": outcome.repair_history,
        "tests": outcome.test_cases.len(),
        "code": outcome.code,
    })
}

fn outcome_summary(outcome: &BuildOutcome) -> Value {
    json!({
        "activated": outcome.activated,
        "repair_attempts": outcome.repair_history.len(),
        "duration_ms": outcome.last_sandbox.duration_ms,
    })
}

fn sandbox_to_json(r: &sandbox::SandboxResult) -> Value {
    json!({
        "success": r.success,
        "output": r.output,
        "error_type": r.error_type,
        "message": r.message,
        "traceback": r.traceback,
        "duration_ms": r.duration_ms,
        "logs": r.logs,
    })
}

#[async_trait]
pub trait CustomToolGateway: Send + Sync {
    async fn run_by_name(&self, name: &str, input: Value, ctx: RunContext)
    -> Result<Value, String>;
}

#[async_trait]
impl CustomToolGateway for ToolService {
    async fn run_by_name(
        &self,
        name: &str,
        input: Value,
        ctx: RunContext,
    ) -> Result<Value, String> {
        Ok(self.run_tool_as(name, input, &ctx).await?)
    }
}

pub struct NullCustomToolGateway;

#[async_trait]
impl CustomToolGateway for NullCustomToolGateway {
    async fn run_by_name(
        &self,
        _name: &str,
        _input: Value,
        _ctx: RunContext,
    ) -> Result<Value, String> {
        Err("custom tools not configured".into())
    }
}

pub type SharedToolService = Arc<ToolService>;
