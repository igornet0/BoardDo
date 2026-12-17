use async_trait::async_trait;
use boarddo_shared::{Node, type_ids};
use serde_json::{Value, json};

use crate::engine::context::ExecutionContext;
use crate::engine::registry::{NodeHandler, NodeOutput};
use crate::tools::service::RunContext;
use boarddo_shared::v2::workflow_principal;

pub struct CustomToolRunNode;

#[async_trait]
impl NodeHandler for CustomToolRunNode {
    fn type_id(&self) -> &'static str {
        type_ids::TOOL_RUN
    }

    async fn execute(&self, node: &Node, ctx: &mut ExecutionContext) -> Result<NodeOutput, String> {
        let name = node
            .config
            .get("tool_name")
            .or_else(|| node.config.get("name"))
            .and_then(Value::as_str)
            .ok_or("missing tool_name")?;

        let raw_input = node
            .config
            .get("input")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let input = ctx.resolve_value(raw_input)?;

        // One run per node of one execution: a resumed or replayed execution
        // gets the stored response instead of a second side effect.
        let key = match node.config.get("idempotency_key") {
            None | Some(Value::Null) => format!("wf:{}:{}", ctx.execution_id, node.id),
            Some(raw) => match ctx.resolve_value(raw.clone())? {
                Value::String(k) => k,
                other => format!("{other}"),
            },
        };
        let run_ctx = RunContext::new(workflow_principal(ctx.workflow_id), Some(key));
        let result = ctx.custom_tools.run_by_name(name, input, run_ctx).await?;
        // A failed run fails the node (and the scenario) unless the scenario handles it.
        let fail_on_error = node
            .config
            .get("fail_on_error")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if fail_on_error && result.get("status").and_then(Value::as_str) == Some("failed") {
            return Err(format!(
                "tool `{name}` failed: {}: {}",
                result
                    .get("error_type")
                    .and_then(Value::as_str)
                    .unwrap_or("Error"),
                result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
            ));
        }
        Ok(NodeOutput::data(result))
    }
}
