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
