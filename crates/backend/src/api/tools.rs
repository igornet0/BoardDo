use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use boarddo_shared::v2::{
    CreateToolGrantRequest, CreateToolRequest, CreateToolScheduleRequest, OWNER_PRINCIPAL,
    ToolAction, ToolGrant, ToolOrigin, UpdateToolScheduleRequest, default_grant_role,
    validate_grant_role, validate_principal,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::AuthPrincipal;
use crate::state::SharedState;
use crate::tools::generate::{self, GenerateToolRequest};
use crate::tools::runtime;
use crate::tools::schedule;
use crate::tools::service::{RunContext, ToolError, ToolService};

/// Tool runs may carry large datasets.
pub const BODY_LIMIT: usize = 32 * 1024 * 1024;

/// JSON error body `{ "error", "kind", "details"? }` with a matching status.
pub struct ApiError(ToolError);

impl From<ToolError> for ApiError {
    fn from(e: ToolError) -> Self {
        Self(e)
    }
}

impl From<String> for ApiError {
    fn from(e: String) -> Self {
        Self(ToolError::Internal(e))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, kind) = match &self.0 {
            ToolError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            ToolError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            ToolError::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid"),
            ToolError::Forbidden(_) => (StatusCode::FORBIDDEN, "forbidden"),
            ToolError::Exhausted(_) => (StatusCode::TOO_MANY_REQUESTS, "budget_exhausted"),
            ToolError::VersionMissing(_) => (StatusCode::CONFLICT, "version_missing"),
            ToolError::BuildFailed { .. } => (StatusCode::UNPROCESSABLE_ENTITY, "build_failed"),
            ToolError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        let mut body = json!({ "error": self.0.message(), "kind": kind });
        if let ToolError::BuildFailed { details, .. } = &self.0 {
            body["details"] = details.clone();
        }
        (status, Json(body)).into_response()
    }
}

type ApiResult = Result<Json<Value>, ApiError>;

/// Runtime, venv, generation and schedules act for the whole office: owner only.
fn require_owner(auth: &AuthPrincipal) -> Result<(), ApiError> {
    if auth.is_owner() {
        Ok(())
    } else {
        Err(ToolError::Forbidden(format!("`{}` is not the owner", auth.as_str())).into())
    }
}

#[derive(Deserialize)]
pub struct FindQuery {
    pub q: Option<String>,
    pub limit: Option<u32>,
}

/// Unified tool registry: every tool id with its contract.
pub async fn catalog() -> Json<Vec<boarddo_shared::v2::ToolDescriptor>> {
    Json(boarddo_shared::v2::all_tools().to_vec())
}

pub async fn list(_auth: AuthPrincipal, State(state): State<SharedState>) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    Ok(Json(json!({ "tools": svc.list().await? })))
}

pub async fn find(
    _auth: AuthPrincipal,
    State(state): State<SharedState>,
    Query(q): Query<FindQuery>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let query = q.q.unwrap_or_default();
    let limit = q.limit.unwrap_or(20);
    Ok(Json(json!({ "tools": svc.find(&query, limit).await? })))
}

pub async fn get(
    _auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let tool = svc.resolve_tool(&id).await?;
    Ok(Json(svc.get_detail(tool.id).await?))
}

/// The creator is the authenticated principal; it may later edit and
/// administer its own tool.
pub async fn create(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Json(body): Json<CreateToolRequest>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let origin = if auth.is_owner() {
        ToolOrigin::User
    } else {
        ToolOrigin::Agent
    };
    Ok(Json(svc.create_tool(body, auth.as_str(), origin).await?))
}

/// New version of an existing tool; a failing build keeps the active version.
pub async fn update(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<CreateToolRequest>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    Ok(Json(svc.update_tool(&id, body, auth.as_str()).await?))
}

/// AI writes, tests and repairs a tool from a description.
pub async fn generate(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Json(body): Json<GenerateToolRequest>,
) -> ApiResult {
    require_owner(&auth)?;
    Ok(Json(generate::generate(&state, body).await?))
}

/// Interpreter in use, the alternatives found and their packages.
pub async fn runtime(_auth: AuthPrincipal) -> ApiResult {
    runtime_status().await
}

async fn runtime_status() -> ApiResult {
    Ok(Json(
        tokio::task::spawn_blocking(runtime::status)
            .await
            .map_err(|e| e.to_string())?,
    ))
}

#[derive(Deserialize)]
pub struct RuntimeBody {
    /// Interpreter path; `null` = automatic (newest found).
    pub python: Option<std::path::PathBuf>,
}

pub async fn set_runtime(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Json(body): Json<RuntimeBody>,
) -> ApiResult {
    require_owner(&auth)?;
    runtime::select(&state.storage, body.python)
        .await
        .map_err(ToolError::Invalid)?;
    runtime_status().await
}

#[derive(Deserialize)]
pub struct VenvBody {
    /// Base interpreter; default = the current one.
    pub python: Option<std::path::PathBuf>,
    /// Allowlisted packages to install (`numpy`, `pandas`, `requests`, `beautifulsoup4`).
    #[serde(default)]
    pub packages: Vec<String>,
}

/// Create the BoardDo tools venv and install packages into it (downloads from PyPI).
pub async fn create_venv(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Json(body): Json<VenvBody>,
) -> ApiResult {
    require_owner(&auth)?;
    let result = runtime::create_venv(&state.storage, body.python, body.packages)
        .await
        .map_err(ToolError::Invalid)?;
    Ok(Json(result))
}

#[derive(Deserialize)]
pub struct RunBody {
    #[serde(default)]
    pub input: Value,
    /// Same key = same run: a finished run replays its response, a running
    /// or interrupted one is refused instead of executing twice.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Optional narrowing: the owner may run as a non-owner principal to
    /// exercise that principal's grants and budgets. Anyone else may only
    /// name itself; the authenticated principal is the default.
    #[serde(default)]
    pub principal: Option<String>,
}

impl RunBody {
    /// The principal always comes from the verified token; the body can only
    /// narrow the owner down to a less privileged principal.
    fn context(&self, auth: &AuthPrincipal) -> Result<RunContext, ApiError> {
        let principal = match self.principal.as_deref() {
            None => auth.as_str().to_string(),
            Some(p) if p == auth.as_str() => p.to_string(),
            Some(p) if auth.is_owner() => {
                validate_principal(p).map_err(ToolError::Invalid)?;
                p.to_string()
            }
            Some(p) => {
                return Err(ToolError::Forbidden(format!(
                    "`{}` cannot act as `{p}`",
                    auth.as_str()
                ))
                .into());
            }
        };
        Ok(RunContext::new(principal, self.idempotency_key.clone()))
    }
}

pub async fn run(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<RunBody>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let ctx = body.context(&auth)?;
    Ok(Json(svc.run_tool_as(&id, body.input, &ctx).await?))
}

pub async fn test_run(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<RunBody>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let ctx = body.context(&auth)?;
    Ok(Json(svc.test_tool_as(&id, body.input, &ctx).await?))
}

pub async fn delete(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    Ok(Json(svc.delete_tool(&id, auth.as_str()).await?))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    pub limit: Option<u32>,
}

/// Who created, changed, deleted the tool or its grants, and when.
pub async fn list_audit(
    _auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(q): Query<AuditQuery>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let tool = svc.resolve_tool(&id).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let audit = state
        .storage
        .list_tool_audit(tool.id, limit)
        .await
        .map_err(internal)?;
    Ok(Json(json!({ "audit": audit })))
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::error!(error = %e, "internal error");
    ApiError(ToolError::Internal("internal server error".to_string()))
}

pub async fn list_grants(
    _auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let tool = svc.resolve_tool(&id).await?;
    let grants = state
        .storage
        .list_tool_grants(tool.id)
        .await
        .map_err(internal)?;
    let now = chrono::Utc::now();
    let mut out = Vec::with_capacity(grants.len());
    for g in grants {
        let usage = state
            .storage
            .tool_grant_usage(g.id, now)
            .await
            .map_err(internal)?;
        let mut v = serde_json::to_value(&g).map_err(internal)?;
        v["live"] = json!(g.is_live(now));
        v["usage_24h"] = json!(usage);
        out.push(v);
    }
    Ok(Json(json!({ "grants": out })))
}

/// Lets a non-owner principal (agent, workflow, schedule) run this tool
/// within the given permissions and daily budgets.
pub async fn create_grant(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<CreateToolGrantRequest>,
) -> ApiResult {
    validate_principal(&body.principal).map_err(ToolError::Invalid)?;
    let role = body.role.clone().unwrap_or_else(default_grant_role);
    validate_grant_role(&role).map_err(ToolError::Invalid)?;
    if body.principal == OWNER_PRINCIPAL {
        return Err(ToolError::Invalid("the owner needs no grant".into()).into());
    }
    if body.max_runs_per_day == Some(0) || body.max_duration_ms_per_day == Some(0) {
        return Err(
            ToolError::Invalid("a zero budget grants nothing; revoke instead".into()).into(),
        );
    }
    let now = chrono::Utc::now();
    if body.expires_at.is_some_and(|e| e <= now) {
        return Err(ToolError::Invalid("expires_at is in the past".into()).into());
    }
    let svc = ToolService::new(state.storage.clone());
    let tool = svc.resolve_tool(&id).await?;
    svc.authorize_manage(&tool, auth.as_str(), ToolAction::Administer)
        .await?;
    if body.principal == auth.as_str() {
        return Err(ToolError::Invalid("a principal can not grant itself".into()).into());
    }
    let grant = ToolGrant {
        id: Uuid::now_v7(),
        tool_id: tool.id,
        principal: body.principal,
        role,
        permissions: body.permissions,
        max_runs_per_day: body.max_runs_per_day,
        max_duration_ms_per_day: body.max_duration_ms_per_day,
        expires_at: body.expires_at,
        revoked_at: None,
        created_by: auth.as_str().to_string(),
        created_at: now,
    };
    state
        .storage
        .insert_tool_grant(&grant)
        .await
        .map_err(internal)?;
    svc.audit(
        &tool,
        auth.as_str(),
        "grant",
        None,
        json!({
            "grant_id": grant.id,
            "principal": grant.principal,
            "role": grant.role,
            "max_runs_per_day": grant.max_runs_per_day,
            "max_duration_ms_per_day": grant.max_duration_ms_per_day,
            "expires_at": grant.expires_at,
        }),
    )
    .await?;
    Ok(Json(serde_json::to_value(&grant).map_err(internal)?))
}

pub async fn revoke_grant(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(grant_id): Path<Uuid>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let existing = state
        .storage
        .get_tool_grant(grant_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ToolError::NotFound("grant not found".into()))?;
    let tool = svc.resolve_tool(&existing.tool_id.to_string()).await?;
    // A grantee may drop its own grant; otherwise administering the tool is required.
    if existing.principal != auth.as_str() {
        svc.authorize_manage(&tool, auth.as_str(), ToolAction::Administer)
            .await?;
    }
    if !state
        .storage
        .revoke_tool_grant(grant_id, chrono::Utc::now())
        .await
        .map_err(internal)?
    {
        return Err(ToolError::NotFound("grant not found or already revoked".into()).into());
    }
    let grant = state
        .storage
        .get_tool_grant(grant_id)
        .await
        .map_err(internal)?;
    svc.audit(
        &tool,
        auth.as_str(),
        "revoke",
        None,
        json!({
            "grant_id": grant_id,
            "principal": existing.principal,
        }),
    )
    .await?;
    Ok(Json(json!({ "revoked": grant_id, "grant": grant })))
}

#[derive(Deserialize)]
pub struct RunsQuery {
    pub limit: Option<u32>,
}

/// Run ledger of a tool: who ran it, under which grant and key, and how it ended.
pub async fn list_runs(
    _auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(q): Query<RunsQuery>,
) -> ApiResult {
    let svc = ToolService::new(state.storage.clone());
    let tool = svc.resolve_tool(&id).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let runs = state
        .storage
        .list_tool_runs(tool.id, limit)
        .await
        .map_err(internal)?;
    Ok(Json(json!({ "runs": runs })))
}

pub async fn list_schedules(_auth: AuthPrincipal, State(state): State<SharedState>) -> ApiResult {
    let schedules = state
        .storage
        .list_tool_schedules()
        .await
        .map_err(internal)?;
    Ok(Json(json!({ "schedules": schedules })))
}

pub async fn create_schedule(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Json(body): Json<CreateToolScheduleRequest>,
) -> ApiResult {
    require_owner(&auth)?;
    let svc = ToolService::new(state.storage.clone());
    let s = schedule::create(&svc, &state.storage, body, chrono::Utc::now()).await?;
    Ok(Json(serde_json::to_value(&s).map_err(internal)?))
}

pub async fn update_schedule(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateToolScheduleRequest>,
) -> ApiResult {
    require_owner(&auth)?;
    let s = schedule::update(&state.storage, id, body).await?;
    Ok(Json(serde_json::to_value(&s).map_err(internal)?))
}

pub async fn delete_schedule(
    auth: AuthPrincipal,
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult {
    require_owner(&auth)?;
    if !state
        .storage
        .delete_tool_schedule(id)
        .await
        .map_err(internal)?
    {
        return Err(ToolError::NotFound("schedule not found".into()).into());
    }
    Ok(Json(json!({ "deleted": id })))
}

/// Runs due schedules now (same path as the background tick).
pub async fn tick_schedules(auth: AuthPrincipal, State(state): State<SharedState>) -> ApiResult {
    require_owner(&auth)?;
    let svc = ToolService::new(state.storage.clone());
    let done = schedule::tick(&svc, &state.storage, chrono::Utc::now()).await?;
    Ok(Json(schedule::outcomes_json(&done)))
}
