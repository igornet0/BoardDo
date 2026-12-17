use async_trait::async_trait;
use boarddo_shared::{Node, type_ids};
use serde_json::{Value, json};
use tokio::time::{Duration, sleep};

use crate::engine::context::ExecutionContext;
use crate::engine::registry::{NodeHandler, NodeOutput};

/// Hard ceiling for `logic.delay`: a node cannot park a run for days and
/// hold a runtime slot forever.
pub const MAX_DELAY_MS: u64 = 3_600_000;

/// Async delay for testing the execution pipeline.
///
/// Config: `{ "ms": 1000 }` (max 1 hour)
pub struct DelayNode;

#[async_trait]
impl NodeHandler for DelayNode {
    fn type_id(&self) -> &'static str {
        type_ids::LOGIC_DELAY
    }

    async fn execute(
        &self,
        node: &Node,
        _ctx: &mut ExecutionContext,
    ) -> Result<NodeOutput, String> {
        let ms = node
            .config
            .get("ms")
            .and_then(Value::as_u64)
            .ok_or_else(|| "logic.delay: missing or invalid `ms`".to_string())?;
        if ms > MAX_DELAY_MS {
            return Err(format!(
                "logic.delay: `ms` must be <= {MAX_DELAY_MS} (1 hour), got {ms}"
            ));
        }

        sleep(Duration::from_millis(ms)).await;

        Ok(NodeOutput::data(json!({ "delayed_ms": ms })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::context::ExecutionContext;
    use boarddo_shared::{Node, Position};
    use serde_json::json;
    use uuid::Uuid;

    fn node(ms: Value) -> Node {
        Node {
            id: "d".into(),
            type_id: type_ids::LOGIC_DELAY.into(),
            category: None,
            position: Position::default(),
            config: json!({ "ms": ms }),
        }
    }

    fn ctx() -> ExecutionContext {
        ExecutionContext::new(Uuid::now_v7(), Uuid::now_v7(), 1, json!({}))
    }

    #[tokio::test]
    async fn rejects_delay_above_one_hour() {
        let mut c = ctx();
        let err = DelayNode
            .execute(&node(json!(MAX_DELAY_MS + 1)), &mut c)
            .await
            .unwrap_err();
        assert!(err.contains("must be <="), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn allows_small_delay() {
        let mut c = ctx();
        let out = DelayNode.execute(&node(json!(1)), &mut c).await.unwrap();
        assert_eq!(out.data["delayed_ms"], 1);
    }
}
