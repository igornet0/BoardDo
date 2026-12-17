use boarddo_shared::{RunWorkflowResponse, WorkflowRecord};
use serde_json::Value;

use crate::state::SharedState;
use crate::triggers::{ManualTriggerIngress, Trigger, TriggerContext};

/// Manual run entrypoint (used by REST `/run`).
pub async fn spawn_execution(
    state: &SharedState,
    wf: &WorkflowRecord,
    trigger: Value,
    trigger_source: &str,
) -> anyhow::Result<RunWorkflowResponse> {
    spawn_execution_scoped(state, wf, trigger, trigger_source, None).await
}

/// Like [`spawn_execution`], with an inherited tool allowlist scope that
/// every node of the run (and of runs it starts) must satisfy, on top of
/// the allowlists of the goals the workflow belongs to.
pub async fn spawn_execution_scoped(
    state: &SharedState,
    wf: &WorkflowRecord,
    trigger: Value,
    trigger_source: &str,
    tool_scope: Option<std::sync::Arc<boarddo_shared::v2::ToolScope>>,
) -> anyhow::Result<RunWorkflowResponse> {
    let mut ctx = match trigger_source {
        "webhook" => TriggerContext::webhook(trigger),
        "schedule" => TriggerContext {
            payload: trigger,
            source: crate::triggers::TriggerSource::Schedule,
            schedule_node_id: None,
            tool_scope: None,
        },
        _ => TriggerContext::manual(trigger),
    };
    ctx.tool_scope = tool_scope;

    match ctx.source {
        crate::triggers::TriggerSource::Manual => ManualTriggerIngress.fire(state, wf, ctx).await,
        crate::triggers::TriggerSource::Webhook => {
            crate::triggers::WebhookTriggerIngress
                .fire(state, wf, ctx)
                .await
        }
        crate::triggers::TriggerSource::Schedule => {
            crate::triggers::ScheduleTriggerIngress
                .fire(state, wf, ctx)
                .await
        }
        crate::triggers::TriggerSource::TelegramUser => {
            crate::triggers::fire_execution(state, wf, ctx).await
        }
    }
}

/// Rate-limit key for a request: the authenticated principal (owner token
/// or agent token), falling back to the peer address.
fn caller_key(req: &axum::extract::Request) -> String {
    if let Some(p) = req.extensions().get::<crate::auth::AuthPrincipal>() {
        return p.as_str().to_string();
    }
    req.extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_else(|| "unknown".into())
}

async fn limited(
    state: crate::state::SharedState,
    req: axum::extract::Request,
    next: axum::middleware::Next,
    prefix: &str,
    limit: usize,
) -> axum::response::Response {
    let key = format!("{prefix}:{}", caller_key(&req));
    if !state.rate_limiter.check_with_limit(&key, limit) {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({ "error": "rate limit exceeded" })),
        )
            .into_response();
    }
    next.run(req).await
}

use axum::response::IntoResponse;

/// `POST /api/workflows/{id}/run` — max 20 manual runs per minute per caller.
pub async fn rate_limit_run(
    axum::extract::State(state): axum::extract::State<crate::state::SharedState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    limited(state, req, next, "run", 20).await
}

/// `POST /api/agent/chat` — max 30 requests per minute per caller (LLM calls cost money).
pub async fn rate_limit_agent_chat(
    axum::extract::State(state): axum::extract::State<crate::state::SharedState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    limited(state, req, next, "agent_chat", 30).await
}

/// `POST /api/connections/{id}/test` — max 10 live tests per minute per caller
/// (each test performs an outbound network call).
pub async fn rate_limit_connection_test(
    axum::extract::State(state): axum::extract::State<crate::state::SharedState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    limited(state, req, next, "connection_test", 10).await
}
