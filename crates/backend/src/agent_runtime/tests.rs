use std::path::PathBuf;
use std::sync::Arc;

use boarddo_shared::ExecutionStatus;
use boarddo_shared::v2::CreateGoalRequest;
use boarddo_telegram::{TelegramEngine, TelegramSessionStore};
use serde_json::json;
use sqlx::sqlite::SqlitePoolOptions;

use crate::connections::StorageConnectionProvider;
use crate::secrets::{EncryptedSqliteSecretStore, SecretStore};
use crate::state::{AppState, SharedState};
use crate::storage::Storage;

async fn test_state() -> SharedState {
    let pool = SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = Storage::from_pool(pool.clone());
    storage.migrate().await.unwrap();
    let secrets = Arc::new(EncryptedSqliteSecretStore::new(pool.clone(), [7u8; 32]));
    secrets.migrate().await.unwrap();
    let secrets_dyn: Arc<dyn SecretStore> = secrets;
    let connections = Arc::new(StorageConnectionProvider::new(
        storage.clone(),
        secrets_dyn.clone(),
    ));
    let telegram_store = Arc::new(TelegramSessionStore::new(pool));
    telegram_store.migrate().await.unwrap();
    let data_dir = PathBuf::from(format!(
        "{}/boarddo-agent-e2e-{}",
        std::env::temp_dir().display(),
        uuid::Uuid::now_v7()
    ));
    let (telegram, _) = TelegramEngine::with_mock(telegram_store, data_dir.clone());
    Arc::new(AppState::new(
        storage,
        secrets_dyn,
        connections,
        Arc::new(telegram),
        data_dir,
    ))
}

#[tokio::test]
async fn scenario_goal_creates_validates_and_runs_workflow() {
    let state = test_state().await;
    let spec = super::spec_from_request(CreateGoalRequest {
        title: "Ship a test scenario".into(),
        text: "Build a log workflow and prove it runs".into(),
        metric: "scenarios_validated".into(),
        target: 1.0,
        deadline: None,
        constraints: json!({}),
        budget: Default::default(),
        policy: Default::default(),
        agent_type_id: "agent.scenario".into(),
        instructions: String::new(),
        tools: vec![],
        tick_interval_secs: Some(5),
        openai_connection_id: None,
        template_id: Some("scenario".into()),
    });
    state.storage.insert_goal_spec(&spec).await.unwrap();
    let mut spec = spec;
    let run = super::start_run(&state, &mut spec, None).await.unwrap();

    super::tick::run_tick(&state, spec.clone(), run.clone())
        .await
        .unwrap();

    let ids = state
        .storage
        .list_goal_run_workflow_ids(run.id)
        .await
        .unwrap();
    assert!(
        !ids.is_empty(),
        "scenario tick should materialize a workflow"
    );
    let wf = state.storage.get_workflow(ids[0]).await.unwrap().unwrap();
    assert!(
        state.engine.validate(&wf.definition).is_ok(),
        "created workflow should validate"
    );

    let execs = state
        .storage
        .list_executions_for_workflow(wf.id, 5)
        .await
        .unwrap();
    assert!(
        execs.iter().any(|e| e.status == ExecutionStatus::Completed),
        "test run should complete: {execs:?}"
    );

    let mem = state.storage.get_memory(run.id, "bootstrap").await.unwrap();
    assert!(mem.is_some(), "bootstrap memory should be written");

    let updated = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
    assert!(
        updated.current >= 1.0,
        "scenarios_validated should advance, current={}",
        updated.current
    );
}

#[tokio::test]
async fn marketing_goal_loop_smoke() {
    use boarddo_shared::v2::{
        ApprovalDecision, ContentDraftStatus, LeadStage, MarketingStage, PlannedToolCall,
    };

    let state = test_state().await;
    let spec = super::spec_from_request(CreateGoalRequest {
        title: "Promote Product X".into(),
        text: "Promote BoardDo. Zero ad budget. Find audience, hypotheses, content, Telegram, leads, learn.".into(),
        metric: "leads_interested".into(),
        target: 10.0,
        deadline: None,
        constraints: json!({
            "product": "BoardDo",
            "budget": 0,
            "target_leads": 10,
            "channel": "telegram",
            "autonomy_level": 2,
            "demo": true
        }),
        budget: Default::default(),
        policy: Default::default(),
        agent_type_id: "agent.marketing".into(),
        instructions: String::new(),
        tools: vec![],
        tick_interval_secs: Some(5),
        openai_connection_id: None,
        template_id: Some("marketing".into()),
    });
    assert_eq!(spec.agent_type_id, "agent.marketing");
    assert!(!spec.tools.is_empty());
    state.storage.insert_goal_spec(&spec).await.unwrap();
    let mut spec = spec;
    let run = super::start_run(&state, &mut spec, None).await.unwrap();

    // Drive the loop: research → audience → hypotheses → content → approval(+approvals) → …
    for _ in 0..24 {
        let current = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
        if current.status == boarddo_shared::v2::GoalRunStatus::WaitingApproval {
            let pending = state
                .storage
                .list_approvals(Some(run.id), true)
                .await
                .unwrap();
            for a in pending {
                let call = PlannedToolCall {
                    id: a
                        .payload
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("approved")
                        .to_string(),
                    type_id: a.tool_type_id.clone(),
                    config: a.payload.get("config").cloned().unwrap_or(json!({})),
                };
                super::execute_approved_tool(&state, &spec, &current, &call)
                    .await
                    .expect("approved publish should succeed in demo mode");
                let mut a = a;
                a.status = ApprovalDecision::Approved;
                a.resolved_at = Some(chrono::Utc::now());
                state.storage.update_approval(&a).await.unwrap();
                let mut resumed = current.clone();
                resumed.status = boarddo_shared::v2::GoalRunStatus::Running;
                resumed.next_tick_at = Some(chrono::Utc::now());
                state.storage.update_goal_run(&resumed).await.unwrap();
            }
            continue;
        }
        if !current.status.is_active() {
            break;
        }
        super::tick::run_tick(&state, spec.clone(), current)
            .await
            .unwrap();

        let stage = state
            .storage
            .get_memory(run.id, "marketing.stage")
            .await
            .unwrap()
            .and_then(|m| m.value.as_str().map(|s| s.to_string()));
        let delta = state
            .storage
            .get_memory(run.id, "strategy_delta")
            .await
            .unwrap();
        if stage.as_deref() == Some(MarketingStage::Research.as_str()) && delta.is_some() {
            // Completed a full loop and returned to research with a strategy delta.
            break;
        }
    }

    let notes = state.storage.list_research_notes(run.id).await.unwrap();
    assert!(!notes.is_empty(), "research notes should be persisted");
    assert!(
        notes
            .iter()
            .any(|n| n.note_type == boarddo_shared::v2::ResearchNoteType::Audience),
        "audience notes expected"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.note_type == boarddo_shared::v2::ResearchNoteType::Pain),
        "pain notes expected"
    );

    let experiments = state.storage.list_experiments(run.id).await.unwrap();
    assert!(
        experiments.len() >= 3,
        "expected >=3 hypotheses, got {}",
        experiments.len()
    );

    let drafts = state.storage.list_content_drafts(run.id).await.unwrap();
    assert!(
        drafts.len() >= 3,
        "expected >=3 drafts, got {}",
        drafts.len()
    );
    assert!(
        drafts
            .iter()
            .any(|d| d.status == ContentDraftStatus::Published),
        "at least one draft should be published (demo/SIMULATED ok)"
    );

    let leads = state.storage.list_leads(run.id, true).await.unwrap();
    assert!(
        !leads.is_empty(),
        "lead should be created from simulated inbound"
    );
    let lead = &leads[0];
    assert!(lead.score > 0, "lead should be scored");
    assert!(
        matches!(
            lead.stage,
            LeadStage::Interested | LeadStage::Qualified | LeadStage::Cold
        ),
        "lead stage={:?}",
        lead.stage
    );
    assert!(
        lead.experiment_id.is_some(),
        "lead should attribute to experiment"
    );
    assert!(lead.simulated, "demo inbound must be marked SIMULATED");

    let convs = state.storage.list_conversations(run.id).await.unwrap();
    assert!(!convs.is_empty(), "conversation should be linked");
    assert_eq!(convs[0].lead_id, Some(lead.id));

    let delta = state
        .storage
        .get_memory(run.id, "strategy_delta")
        .await
        .unwrap();
    assert!(delta.is_some(), "strategy_delta must be generated");

    let snap = state
        .storage
        .marketing_snapshot(spec.id, run.id, &spec.constraints)
        .await
        .unwrap();
    assert!(snap.funnel.research_notes > 0);
    assert!(snap.funnel.hypotheses >= 3);
    assert!(snap.funnel.drafts >= 3);
    assert!(snap.funnel.published >= 1);
    assert!(snap.funnel.leads >= 1 || snap.leads.iter().any(|l| l.simulated));

    // Next tick must be able to read strategy_delta (already stored under memory key).
    let _ = super::marketing::marketing_plan(
        &state,
        &spec,
        &state.storage.get_goal_run(run.id).await.unwrap().unwrap(),
        &experiments,
    )
    .await;
}

#[tokio::test]
async fn content_engine_project_adapt_and_publish() {
    let state = test_state().await;
    let spec = super::spec_from_request(CreateGoalRequest {
        title: "BoardDo Content".into(),
        text: "Promote BoardDo to developers".into(),
        metric: "leads_interested".into(),
        target: 5.0,
        deadline: None,
        constraints: json!({
            "product": "BoardDo",
            "channels": ["telegram", "blog"],
            "autonomy_level": 2,
            "demo": true
        }),
        budget: Default::default(),
        policy: Default::default(),
        agent_type_id: "agent.content".into(),
        instructions: String::new(),
        tools: vec![],
        tick_interval_secs: Some(5),
        openai_connection_id: None,
        template_id: Some("content".into()),
    });
    state.storage.insert_goal_spec(&spec).await.unwrap();
    let mut spec = spec;
    let run = super::start_run(&state, &mut spec, None).await.unwrap();

    let gateway = super::tools::ToolGateway::new();
    gateway
        .execute(
            &state,
            &spec,
            &run,
            &boarddo_shared::v2::PlannedToolCall {
                id: "s".into(),
                type_id: "strategy.create".into(),
                config: json!({}),
            },
        )
        .await
        .unwrap();
    gateway
        .execute(
            &state,
            &spec,
            &run,
            &boarddo_shared::v2::PlannedToolCall {
                id: "i".into(),
                type_id: "idea.generate".into(),
                config: json!({ "count": 3 }),
            },
        )
        .await
        .unwrap();
    let article = gateway
        .execute(
            &state,
            &spec,
            &run,
            &boarddo_shared::v2::PlannedToolCall {
                id: "c".into(),
                type_id: "content.create".into(),
                config: json!({
                    "format": "article",
                    "channel": "blog",
                    "title": "Goal runtime guide"
                }),
            },
        )
        .await
        .unwrap();
    let article_id = article
        .get("content")
        .and_then(|c| c.get("id"))
        .and_then(|v| v.as_str())
        .unwrap();
    let adapted = gateway
        .execute(
            &state,
            &spec,
            &run,
            &boarddo_shared::v2::PlannedToolCall {
                id: "a".into(),
                type_id: "content.adapt".into(),
                config: json!({
                    "source_content_id": article_id,
                    "target_channel": "telegram",
                    "target_format": "telegram_post"
                }),
            },
        )
        .await
        .unwrap();
    let tg_id = adapted
        .get("content")
        .and_then(|c| c.get("id"))
        .and_then(|v| v.as_str())
        .unwrap();
    gateway
        .execute(
            &state,
            &spec,
            &run,
            &boarddo_shared::v2::PlannedToolCall {
                id: "cr".into(),
                type_id: "content.critique".into(),
                config: json!({ "content_id": tg_id }),
            },
        )
        .await
        .unwrap();
    gateway
        .execute(
            &state,
            &spec,
            &run,
            &boarddo_shared::v2::PlannedToolCall {
                id: "p".into(),
                type_id: "publish.send".into(),
                config: json!({ "content_id": tg_id }),
            },
        )
        .await
        .unwrap();

    let snap = state
        .storage
        .content_engine_snapshot(spec.id, run.id)
        .await
        .unwrap();
    assert!(snap.project.is_some());
    assert!(snap.strategy.is_some());
    assert!(snap.ideas.len() >= 3);
    assert!(snap.items.len() >= 2);
    assert!(snap.graph_edges.len() >= 1);
    assert!(snap.publications.len() >= 1);
}

#[test]
fn registry_includes_fetch_and_analyze() {
    let reg = crate::engine::registry::NodeRegistry::with_defaults();
    assert!(reg.contains("web.fetch"));
    assert!(reg.contains("ai.analyze"));
}

#[tokio::test]
async fn approval_resolves_only_once() {
    use boarddo_shared::v2::{AgentApproval, ApprovalDecision};

    let state = test_state().await;
    let spec = super::spec_from_request(CreateGoalRequest {
        title: "Approval race".into(),
        text: "Resolve one approval twice".into(),
        metric: "scenarios_validated".into(),
        target: 1.0,
        deadline: None,
        constraints: json!({}),
        budget: Default::default(),
        policy: Default::default(),
        agent_type_id: "agent.scenario".into(),
        instructions: String::new(),
        tools: vec![],
        tick_interval_secs: Some(5),
        openai_connection_id: None,
        template_id: Some("scenario".into()),
    });
    state.storage.insert_goal_spec(&spec).await.unwrap();
    let mut spec = spec;
    let run = super::start_run(&state, &mut spec, None).await.unwrap();

    let mut a = AgentApproval {
        id: uuid::Uuid::now_v7(),
        run_id: run.id,
        goal_id: spec.id,
        title: "Send".into(),
        description: None,
        capability: "telegram.send".into(),
        tool_type_id: "telegram.send_message".into(),
        payload: json!({}),
        status: ApprovalDecision::Pending,
        created_at: chrono::Utc::now(),
        resolved_at: None,
    };
    state.storage.insert_approval(&a).await.unwrap();

    a.status = ApprovalDecision::Approved;
    a.resolved_at = Some(chrono::Utc::now());
    assert!(state.storage.resolve_pending_approval(&a).await.unwrap());
    a.status = ApprovalDecision::Rejected;
    assert!(!state.storage.resolve_pending_approval(&a).await.unwrap());
    let stored = state.storage.get_approval(a.id).await.unwrap().unwrap();
    assert_eq!(stored.status, ApprovalDecision::Approved);
}

// ---- Unified risk policy: workflow preflight + approval binding ----

async fn risk_fixture(
    grant_github: bool,
    require_approval: &[&str],
) -> (
    SharedState,
    boarddo_shared::v2::GoalSpec,
    boarddo_shared::v2::GoalRun,
    boarddo_shared::WorkflowRecord,
) {
    risk_fixture_with(grant_github, require_approval, true).await
}

/// `allow_cmd` puts `projecthub.command` into the goal allowlist; without it
/// the workflow's `cmd` node is outside the goal's tools.
async fn risk_fixture_with(
    grant_github: bool,
    require_approval: &[&str],
    allow_cmd: bool,
) -> (
    SharedState,
    boarddo_shared::v2::GoalSpec,
    boarddo_shared::v2::GoalRun,
    boarddo_shared::WorkflowRecord,
) {
    use boarddo_shared::{CreateWorkflowRequest, Edge, Node, Position};

    let state = test_state().await;
    let mut spec = super::spec_from_request(CreateGoalRequest {
        title: "Risk preflight".into(),
        text: "Run a workflow with an irreversible node".into(),
        metric: "scenarios_validated".into(),
        target: 1.0,
        deadline: None,
        constraints: json!({}),
        budget: Default::default(),
        policy: Default::default(),
        agent_type_id: "agent.scenario".into(),
        instructions: String::new(),
        tools: vec![],
        tick_interval_secs: Some(5),
        openai_connection_id: None,
        template_id: Some("scenario".into()),
    });
    spec.budget.allow.retain(|c| c.as_str() != "github.write");
    if grant_github {
        spec.budget = spec.budget.clone().grant("github.write");
    }
    spec.policy.require_approval = require_approval.iter().map(|s| s.to_string()).collect();
    if allow_cmd {
        spec.tools.push(boarddo_shared::v2::AgentTool {
            type_id: "projecthub.command".into(),
            title: None,
            config: json!({}),
        });
    }
    state.storage.insert_goal_spec(&spec).await.unwrap();
    let run = super::start_run(&state, &mut spec, None).await.unwrap();

    let node = |id: &str, type_id: &str, config: serde_json::Value| Node {
        id: id.into(),
        type_id: type_id.into(),
        category: None,
        position: Position { x: 0.0, y: 0.0 },
        config,
    };
    let wf = state
        .storage
        .create_workflow(CreateWorkflowRequest {
            name: "risky".into(),
            description: String::new(),
            status: Default::default(),
            nodes: vec![
                node("t", "trigger.manual", json!({})),
                node("cmd", "projecthub.command", json!({ "command": "noop" })),
            ],
            edges: vec![Edge {
                id: "e".into(),
                source: "t".into(),
                target: "cmd".into(),
                source_port: None,
                target_port: None,
            }],
        })
        .await
        .unwrap();
    (state, spec, run, wf)
}

fn call(type_id: &str, config: serde_json::Value) -> boarddo_shared::v2::PlannedToolCall {
    boarddo_shared::v2::PlannedToolCall {
        id: "c1".into(),
        type_id: type_id.into(),
        config,
    }
}

#[tokio::test]
async fn workflow_run_with_irreversible_node_needs_approval() {
    let (state, spec, run, wf) = risk_fixture(true, &["github.write"]).await;
    let err = super::tools::ToolGateway::new()
        .execute(
            &state,
            &spec,
            &run,
            &call("workflow.run", json!({ "workflow_id": wf.id })),
        )
        .await
        .unwrap_err();
    assert_eq!(
        boarddo_shared::v2::parse_needs_approval(&err).as_deref(),
        Some("github.write"),
        "{err}"
    );
    let execs = state
        .storage
        .list_executions_for_workflow(wf.id, 5)
        .await
        .unwrap();
    assert!(execs.is_empty(), "nothing may execute before approval");
}

#[tokio::test]
async fn workflow_node_without_capability_is_denied() {
    let (state, spec, run, wf) = risk_fixture(false, &[]).await;
    for type_id in ["workflow.run", "workflow.activate"] {
        let err = super::tools::ToolGateway::new()
            .execute(
                &state,
                &spec,
                &run,
                &call(type_id, json!({ "workflow_id": wf.id })),
            )
            .await
            .unwrap_err();
        assert!(err.starts_with("policy: node `cmd`"), "{type_id}: {err}");
    }
    let stored = state.storage.get_workflow(wf.id).await.unwrap().unwrap();
    assert_ne!(stored.status, boarddo_shared::WorkflowStatus::Active);
}

#[tokio::test]
async fn approved_workflow_call_is_bound_to_version() {
    let (state, spec, run, wf) = risk_fixture(true, &["github.write"]).await;
    let pinned = super::tools::pin_approval_config(&state, &json!({ "workflow_id": wf.id })).await;
    assert_eq!(
        pinned[super::tools::APPROVED_WORKFLOW_VERSION],
        json!(wf.version)
    );

    // Unpinned approval is rejected.
    let err = super::tick::execute_approved_tool(
        &state,
        &spec,
        &run,
        &call("workflow.activate", json!({ "workflow_id": wf.id })),
    )
    .await
    .unwrap_err();
    assert!(err.contains("not bound to a workflow version"), "{err}");

    // Edit after approval invalidates it.
    let mut def = wf.definition.clone();
    def.nodes[1].config = json!({ "command": "rm -rf" });
    state
        .storage
        .update_workflow(
            wf.id,
            boarddo_shared::UpdateWorkflowRequest {
                name: wf.name.clone(),
                description: String::new(),
                status: wf.status,
                nodes: def.nodes,
                edges: def.edges,
            },
        )
        .await
        .unwrap();
    let err = super::tick::execute_approved_tool(
        &state,
        &spec,
        &run,
        &call("workflow.activate", pinned.clone()),
    )
    .await
    .unwrap_err();
    assert!(err.contains("workflow changed since approval"), "{err}");

    // Re-pinned approval on the current version activates.
    let repinned =
        super::tools::pin_approval_config(&state, &json!({ "workflow_id": wf.id })).await;
    let out = super::tick::execute_approved_tool(
        &state,
        &spec,
        &run,
        &call("workflow.activate", repinned),
    )
    .await
    .unwrap();
    // A manual-trigger graph is not armed by the runtime (it falls back to
    // draft), so assert on the activation result itself.
    assert_eq!(out["ok"], json!(true), "{out}");
    assert_eq!(out["workflow"]["status"], json!("active"), "{out}");
}

#[tokio::test]
async fn approval_does_not_outrank_kill_switch_or_deny() {
    let (state, mut spec, run, wf) = risk_fixture(true, &["github.write"]).await;
    let pinned = super::tools::pin_approval_config(&state, &json!({ "workflow_id": wf.id })).await;

    spec.policy.kill_switch = true;
    let err = super::tick::execute_approved_tool(
        &state,
        &spec,
        &run,
        &call("workflow.activate", pinned.clone()),
    )
    .await
    .unwrap_err();
    assert!(err.starts_with("policy:"), "{err}");

    // Capability revoked after the approval was queued.
    spec.policy.kill_switch = false;
    spec.budget = spec.budget.clone().forbid("github.write");
    let err =
        super::tick::execute_approved_tool(&state, &spec, &run, &call("workflow.activate", pinned))
            .await
            .unwrap_err();
    assert!(err.starts_with("policy: node `cmd`"), "{err}");
    let stored = state.storage.get_workflow(wf.id).await.unwrap().unwrap();
    assert_ne!(stored.status, boarddo_shared::WorkflowStatus::Active);
}

// ---- Replanning: limits, stop conditions, escalation ----

async fn replan_fixture(
    limits: boarddo_shared::v2::ReplanLimits,
) -> (
    SharedState,
    boarddo_shared::v2::GoalSpec,
    boarddo_shared::v2::GoalRun,
) {
    let state = test_state().await;
    let mut spec = super::spec_from_request(CreateGoalRequest {
        title: "Unreachable".into(),
        text: "A goal the runtime cannot reach".into(),
        metric: "scenarios_validated".into(),
        target: 100.0,
        deadline: None,
        constraints: json!({}),
        budget: Default::default(),
        policy: Default::default(),
        agent_type_id: "agent.scenario".into(),
        instructions: String::new(),
        tools: vec![],
        tick_interval_secs: Some(5),
        openai_connection_id: None,
        template_id: Some("scenario".into()),
    });
    spec.policy.replan = limits;
    state.storage.insert_goal_spec(&spec).await.unwrap();
    let run = super::start_run(&state, &mut spec, None).await.unwrap();
    (state, spec, run)
}

#[tokio::test]
async fn total_tick_limit_fails_run_through_tick() {
    use boarddo_shared::v2::{GoalRunStatus, ReplanLimits};
    let (state, spec, run) = replan_fixture(ReplanLimits {
        max_total_ticks: 1,
        ..Default::default()
    })
    .await;
    super::tick::run_tick(&state, spec.clone(), run.clone())
        .await
        .unwrap();
    let after = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
    assert_eq!(after.status, GoalRunStatus::Failed);
    assert!(after.error.unwrap_or_default().contains("tick limit"));
    assert!(after.finished_at.is_some());
    let audit = state.storage.list_audit(run.id, 200).await.unwrap();
    assert!(audit.iter().any(|e| e.kind == "replan.stop"));
}

#[tokio::test]
async fn stagnation_escalates_persists_counters_and_blocks_ticks() {
    use boarddo_shared::v2::{ApprovalDecision, ESCALATION_TOOL, GoalRunStatus, ReplanLimits};
    let (state, spec, run) = replan_fixture(ReplanLimits {
        max_consecutive_failed_ticks: 0,
        max_ticks_without_progress: 1,
        max_total_ticks: 0,
        max_escalations: 3,
    })
    .await;
    // Tick 1 sets the baseline, tick 2 shows no progress → escalation.
    for _ in 0..2 {
        let current = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
        if current.status != GoalRunStatus::Running {
            break;
        }
        super::tick::run_tick(&state, spec.clone(), current)
            .await
            .unwrap();
    }
    let after = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
    assert_eq!(after.status, GoalRunStatus::WaitingApproval, "{after:?}");
    assert_eq!(after.replan.escalations, 1);
    assert!(after.replan.ticks_without_progress >= 1);
    let approvals = state
        .storage
        .list_approvals(Some(run.id), false)
        .await
        .unwrap();
    let esc: Vec<_> = approvals
        .iter()
        .filter(|a| a.tool_type_id == ESCALATION_TOOL && a.status == ApprovalDecision::Pending)
        .collect();
    assert_eq!(esc.len(), 1);

    // While the escalation is pending the run does not plan or act.
    let ticks = after.tick_count;
    super::tick::run_tick(&state, spec.clone(), after)
        .await
        .unwrap();
    let still = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
    assert_eq!(still.status, GoalRunStatus::WaitingApproval);
    assert_eq!(still.tick_count, ticks);
}

#[tokio::test]
async fn escalation_approve_resets_window_and_reject_stops() {
    use boarddo_shared::v2::{ApprovalDecision, ESCALATION_TOOL, GoalRunStatus, ReplanLimits};
    for approve in [true, false] {
        let (state, spec, run) = replan_fixture(ReplanLimits {
            max_consecutive_failed_ticks: 0,
            max_ticks_without_progress: 1,
            max_total_ticks: 0,
            max_escalations: 3,
        })
        .await;
        for _ in 0..2 {
            let current = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
            if current.status != GoalRunStatus::Running {
                break;
            }
            super::tick::run_tick(&state, spec.clone(), current)
                .await
                .unwrap();
        }
        let esc = state
            .storage
            .list_approvals(Some(run.id), false)
            .await
            .unwrap()
            .into_iter()
            .find(|a| a.tool_type_id == ESCALATION_TOOL)
            .expect("escalation approval");
        let decision = if approve {
            ApprovalDecision::Approved
        } else {
            ApprovalDecision::Rejected
        };
        // Goes through the HTTP handler path: no gateway execution for escalations.
        let _ = crate::api::goals::resolve_approval(state.clone(), esc.id, decision)
            .await
            .unwrap();
        // Second resolution is refused (one-shot).
        assert!(
            crate::api::goals::resolve_approval(state.clone(), esc.id, decision)
                .await
                .is_err()
        );
        let after = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
        let audit = state.storage.list_audit(run.id, 200).await.unwrap();
        assert!(!audit.iter().any(|e| {
            e.kind == "act"
                && e.payload
                    .as_ref()
                    .and_then(|p| p.get("type_id"))
                    .and_then(|v| v.as_str())
                    == Some(ESCALATION_TOOL)
        }));
        if approve {
            assert_eq!(after.status, GoalRunStatus::Running);
            assert_eq!(after.replan.ticks_without_progress, 0);
            assert_eq!(after.replan.escalations, 1);
            assert!(after.replan.last_reason.unwrap().contains("continue"));
            assert!(after.next_tick_at.is_some());
        } else {
            assert_eq!(after.status, GoalRunStatus::Stopped);
            assert!(after.error.unwrap().starts_with("escalation rejected"));
            assert!(after.finished_at.is_some());
        }
    }
}

#[tokio::test]
async fn escalation_on_finished_run_does_not_revive_it() {
    use boarddo_shared::v2::{AgentApproval, ApprovalDecision, ESCALATION_TOOL, GoalRunStatus};
    let (state, spec, mut run) = replan_fixture(Default::default()).await;
    run.status = GoalRunStatus::Stopped;
    state.storage.update_goal_run(&run).await.unwrap();
    let a = AgentApproval {
        id: uuid::Uuid::now_v7(),
        run_id: run.id,
        goal_id: spec.id,
        title: "Goal needs a decision".into(),
        description: None,
        capability: ESCALATION_TOOL.into(),
        tool_type_id: ESCALATION_TOOL.into(),
        payload: json!({ "reason": "x" }),
        status: ApprovalDecision::Pending,
        created_at: chrono::Utc::now(),
        resolved_at: None,
    };
    state.storage.insert_approval(&a).await.unwrap();
    let _ = crate::api::goals::resolve_approval(state.clone(), a.id, ApprovalDecision::Approved)
        .await
        .unwrap();
    let after = state.storage.get_goal_run(run.id).await.unwrap().unwrap();
    assert_eq!(after.status, GoalRunStatus::Stopped);
}

// ---- goal allowlist: negative tests across nesting levels ----

#[tokio::test]
async fn workflow_with_unlisted_node_is_denied_before_anything_runs() {
    // github.write is granted, so only the allowlist can refuse the node.
    let (state, spec, run, wf) = risk_fixture_with(true, &[], false).await;
    let err = super::tools::ToolGateway::new()
        .execute(
            &state,
            &spec,
            &run,
            &call("workflow.run", json!({ "workflow_id": wf.id })),
        )
        .await
        .unwrap_err();
    assert!(err.starts_with("policy: node `cmd`"), "{err}");
    assert!(err.contains("allowlist"), "{err}");
    let execs = state
        .storage
        .list_executions_for_workflow(wf.id, 10)
        .await
        .unwrap();
    assert!(execs.is_empty(), "nothing may start: {execs:?}");
}

#[tokio::test]
async fn goal_linked_workflow_started_without_scope_still_fails_closed() {
    // A direct start (API/trigger, no inherited scope) of a workflow that a
    // goal owns must still be bound by that goal's allowlist.
    let (state, _spec, run, wf) = risk_fixture_with(true, &[], false).await;
    state
        .storage
        .link_goal_run_workflow(run.id, wf.id)
        .await
        .unwrap();
    let err = crate::api::run::spawn_execution(&state, &wf, json!({}), "manual")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("policy: node `cmd`"), "{err}");
    assert!(
        state
            .storage
            .list_executions_for_workflow(wf.id, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn executor_rechecks_scope_right_before_each_node() {
    // Bypass every pre-check and hand the engine a scoped run directly: the
    // executor itself must refuse the node.
    let (state, _spec, _run, wf) = risk_fixture_with(true, &[], false).await;
    let scope = boarddo_shared::v2::ToolScope::new().with("goal:test", vec!["web.search".into()]);
    let res = state
        .engine
        .execute_scoped(
            uuid::Uuid::now_v7(),
            wf.id,
            wf.version,
            &wf.definition,
            json!({}),
            Some("manual"),
            Some(Arc::new(scope)),
            None,
        )
        .await;
    assert_eq!(res.status, ExecutionStatus::Failed, "{:?}", res.error);
    let err = res.error.unwrap_or_default();
    assert!(
        err.contains("policy: node `cmd`") && err.contains("allowlist"),
        "{err}"
    );
    assert!(
        !res.node_executions
            .iter()
            .any(|n| n.node_id == "cmd" && n.status == ExecutionStatus::Completed),
        "the denied node must not succeed"
    );
}

/// A goal that may only run the custom tool `allowed_tool`.
async fn named_tool_fixture() -> (
    SharedState,
    boarddo_shared::v2::GoalSpec,
    boarddo_shared::v2::GoalRun,
    boarddo_shared::WorkflowRecord,
) {
    use boarddo_shared::{CreateWorkflowRequest, Edge, Node, Position};
    let (state, mut spec, _run, _wf) = risk_fixture_with(true, &[], false).await;
    spec.id = uuid::Uuid::now_v7();
    // Grant the capability so only the allowlist can refuse a call.
    spec.budget = spec.budget.clone().grant("tool.execute");
    spec.tools
        .retain(|t| !boarddo_shared::v2::runs_named_tool(&t.type_id));
    spec.tools.push(boarddo_shared::v2::AgentTool {
        type_id: "tool.run:allowed_tool".into(),
        title: None,
        config: json!({}),
    });
    state.storage.insert_goal_spec(&spec).await.unwrap();
    let run = super::start_run(&state, &mut spec, None).await.unwrap();
    let node = |id: &str, type_id: &str, config: serde_json::Value| Node {
        id: id.into(),
        type_id: type_id.into(),
        category: None,
        position: Position { x: 0.0, y: 0.0 },
        config,
    };
    let wf = state
        .storage
        .create_workflow(CreateWorkflowRequest {
            name: "nested-tool".into(),
            description: String::new(),
            status: Default::default(),
            nodes: vec![
                node("t", "trigger.manual", json!({})),
                node("inner", "tool.run", json!({ "tool_name": "other_tool" })),
            ],
            edges: vec![Edge {
                id: "e".into(),
                source: "t".into(),
                target: "inner".into(),
                source_port: None,
                target_port: None,
            }],
        })
        .await
        .unwrap();
    (state, spec, run, wf)
}

#[tokio::test]
async fn nested_tool_run_to_unlisted_custom_tool_is_denied() {
    let (state, spec, run, wf) = named_tool_fixture().await;
    let err = super::tools::ToolGateway::new()
        .execute(
            &state,
            &spec,
            &run,
            &call("workflow.run", json!({ "workflow_id": wf.id })),
        )
        .await
        .unwrap_err();
    assert!(err.starts_with("policy: node `inner`"), "{err}");
    assert!(err.contains("custom tool `other_tool`"), "{err}");
    assert!(
        state
            .storage
            .list_executions_for_workflow(wf.id, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn agent_tool_run_respects_named_allowlist_and_aliases() {
    let (state, spec, run, _wf) = named_tool_fixture().await;
    let gw = super::tools::ToolGateway::new();
    for (type_id, cfg) in [
        ("tool.run", json!({ "name": "other_tool" })),
        ("run_tool", json!({ "tool_name": "other_tool" })),
        ("tool.run", json!({})),
    ] {
        let err = gw
            .execute(&state, &spec, &run, &call(type_id, cfg.clone()))
            .await
            .unwrap_err();
        assert!(err.starts_with("policy:"), "{type_id} {cfg}: {err}");
    }
    // The listed tool passes the allowlist (and then fails only because it
    // does not exist, which is a different, non-policy error).
    let err = gw
        .execute(
            &state,
            &spec,
            &run,
            &call("run_tool", json!({ "name": "allowed_tool" })),
        )
        .await
        .unwrap_err();
    assert!(!err.starts_with("policy:"), "{err}");
}
