//! Execution Center: one feed of events from every engine (workflow
//! executions, goal runs, approvals, tool calls, model calls, Python tools)
//! plus a per-engine state summary.
//!
//! The backend reads each source separately; merging, ordering, paging and
//! severity classification live here as pure functions so they are tested
//! without a database.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedSource {
    /// Workflow executions and their failed nodes.
    Workflow,
    /// Goal-run audit trail (ticks, actions, budget, replanning).
    Goal,
    /// Approvals requested by goal runs (including escalations).
    Approval,
    /// Tool calls recorded in the idempotency journal.
    ToolCall,
    /// Model calls recorded in the execution ledger.
    ModelCall,
    /// Python tool runs from the tool factory.
    PythonTool,
}

impl FeedSource {
    pub const ALL: [FeedSource; 6] = [
        FeedSource::Workflow,
        FeedSource::Goal,
        FeedSource::Approval,
        FeedSource::ToolCall,
        FeedSource::ModelCall,
        FeedSource::PythonTool,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FeedSource::Workflow => "workflow",
            FeedSource::Goal => "goal",
            FeedSource::Approval => "approval",
            FeedSource::ToolCall => "tool_call",
            FeedSource::ModelCall => "model_call",
            FeedSource::PythonTool => "python_tool",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s)
    }
}

/// Severity, ordered so `level >= min_level` filters work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedLevel {
    Info,
    Success,
    /// Needs attention: waiting on a person, unknown outcome, denied.
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedItem {
    /// Unique within the feed: `<source>:<row id>[:<suffix>]`.
    pub id: String,
    pub source: FeedSource,
    pub at: DateTime<Utc>,
    /// Source-specific event kind (`execution`, `act`, `budget.exhausted`, ...).
    pub kind: String,
    pub level: FeedLevel,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

pub const FEED_DEFAULT_LIMIT: usize = 100;
pub const FEED_MAX_LIMIT: usize = 500;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FeedQuery {
    /// Empty = every source.
    #[serde(default)]
    pub sources: Vec<FeedSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_level: Option<FeedLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<Uuid>,
    /// Page cursor: only items strictly older than this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<DateTime<Utc>>,
    /// Tie-breaker for `before`: items at exactly `before` are included when
    /// their id sorts below this one (feed order is `at` desc, `id` desc).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl FeedQuery {
    pub fn effective_limit(&self) -> usize {
        self.limit
            .unwrap_or(FEED_DEFAULT_LIMIT)
            .clamp(1, FEED_MAX_LIMIT)
    }

    /// Whether an item lies past the page cursor `(before, before_id)`.
    pub fn after_cursor(&self, at: DateTime<Utc>, id: &str) -> bool {
        self.before.is_none_or(|b| {
            at < b || (at == b && self.before_id.as_deref().is_some_and(|bid| id < bid))
        })
    }

    pub fn wants(&self, source: FeedSource) -> bool {
        // A run filter only matches goal-scoped sources, a workflow filter
        // only workflow-scoped ones; anything else would return unrelated rows.
        if self.run_id.is_some()
            && !matches!(
                source,
                FeedSource::Goal
                    | FeedSource::Approval
                    | FeedSource::ToolCall
                    | FeedSource::ModelCall
            )
        {
            return false;
        }
        if self.workflow_id.is_some()
            && !matches!(source, FeedSource::Workflow | FeedSource::ModelCall)
        {
            return false;
        }
        self.sources.is_empty() || self.sources.contains(&source)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedPage {
    pub items: Vec<FeedItem>,
    /// Pass as `before` (with `next_before_id` as `before_id`) to get the
    /// next page; `None` when this page is the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_id: Option<String>,
}

/// Merges per-source lists (each already limited) into one page, newest
/// first. Applies the cursor and level filter again so a source that
/// over-fetched cannot leak older or quieter items.
pub fn merge_feed(parts: Vec<Vec<FeedItem>>, q: &FeedQuery) -> FeedPage {
    merge_feed_bounded(parts, q, None)
}

/// [`merge_feed`] for sources read only partially. `horizon` is the newest
/// point down to which some source was *not* read completely: items at or
/// older than it may be missing, so they are dropped and the page always
/// reports a cursor, letting the next page re-read that region in full.
pub fn merge_feed_bounded(
    parts: Vec<Vec<FeedItem>>,
    q: &FeedQuery,
    horizon: Option<DateTime<Utc>>,
) -> FeedPage {
    let limit = q.effective_limit();
    let mut items: Vec<FeedItem> = parts
        .into_iter()
        .flatten()
        .filter(|i| q.after_cursor(i.at, &i.id))
        .filter(|i| horizon.is_none_or(|h| i.at > h))
        .filter(|i| q.min_level.is_none_or(|m| i.level >= m))
        .filter(|i| q.wants(i.source))
        .collect();
    items.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    items.dedup_by(|a, b| a.id == b.id);
    let more = items.len() > limit;
    items.truncate(limit);
    // The cursor is the full (at, id) position of the last item, so groups of
    // items sharing one timestamp may be split across pages without loss.
    let (next_before, next_before_id) = match (more || horizon.is_some(), items.last(), horizon) {
        (true, Some(last), _) => (Some(last.at), Some(last.id.clone())),
        // Nothing newer than the horizon: the next page starts at the
        // horizon itself (inclusive).
        (true, None, Some(h)) => (Some(h + chrono::Duration::nanoseconds(1)), None),
        _ => (None, None),
    };
    FeedPage {
        items,
        next_before,
        next_before_id,
    }
}

/// Workflow execution / node status → level.
pub fn workflow_level(status: &str) -> FeedLevel {
    match status {
        "completed" => FeedLevel::Success,
        "failed" => FeedLevel::Error,
        "cancelled" => FeedLevel::Warning,
        _ => FeedLevel::Info,
    }
}

/// Goal audit kind → level. Unknown kinds are informational.
pub fn goal_audit_level(kind: &str, message: Option<&str>) -> FeedLevel {
    let k = kind.to_ascii_lowercase();
    let errorish = [
        "error",
        "fail",
        "exhausted",
        "replan.stop",
        "escalation.stop",
    ];
    let warnish = [
        "deny",
        "denied",
        "escalation",
        "replan",
        "approval",
        "paused",
        "limit",
    ];
    if errorish.iter().any(|w| k.contains(w)) {
        FeedLevel::Error
    } else if warnish.iter().any(|w| k.contains(w)) {
        FeedLevel::Warning
    } else if k.contains("succeed") || k.contains("goal_reached") || k == "done" {
        FeedLevel::Success
    } else if message.is_some_and(|m| m.to_ascii_lowercase().starts_with("error")) {
        FeedLevel::Error
    } else {
        FeedLevel::Info
    }
}

/// Goal run status → level (used for run-level items and engine state).
pub fn goal_run_level(status: &str) -> FeedLevel {
    match status {
        "succeeded" => FeedLevel::Success,
        "failed" => FeedLevel::Error,
        "waiting_approval" | "paused" | "stopped" => FeedLevel::Warning,
        _ => FeedLevel::Info,
    }
}

pub fn approval_level(status: &str) -> FeedLevel {
    match status {
        "pending" => FeedLevel::Warning,
        "approved" => FeedLevel::Success,
        "rejected" => FeedLevel::Warning,
        _ => FeedLevel::Info,
    }
}

/// Journal status → level. `started` with a finished row cannot happen; an
/// open `started` row is an in-flight or interrupted call whose effect is
/// unknown, so it needs attention once it is not fresh.
pub fn tool_call_level(status: &str, retry_safe: bool) -> FeedLevel {
    match status {
        "succeeded" => FeedLevel::Success,
        "failed" if retry_safe => FeedLevel::Warning,
        "failed" => FeedLevel::Error,
        "started" => FeedLevel::Warning,
        // Settled by an operator.
        "resolved_succeeded" | "no_effect" => FeedLevel::Info,
        _ => FeedLevel::Warning,
    }
}

pub fn python_tool_level(status: &str) -> FeedLevel {
    match status {
        "success" => FeedLevel::Success,
        _ => FeedLevel::Error,
    }
}

/// Per-engine counters for the state panel.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EngineState {
    pub source: Option<FeedSource>,
    /// Currently executing (running workflows / runs / in-flight calls).
    pub active: i64,
    /// Waiting on a person (pending approvals, paused runs, unsettled calls).
    pub attention: i64,
    /// Failures in the window.
    pub failed: i64,
    /// Successful results in the window.
    pub succeeded: i64,
    /// Rows in the window.
    pub total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_at: Option<DateTime<Utc>>,
    /// Extra source-specific numbers (e.g. `cost_usd`, `unpriced_calls`).
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub extra: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionCenterState {
    pub generated_at: DateTime<Utc>,
    /// Counters for finished work cover `[since, generated_at]`; `active`
    /// and `attention` are current regardless of the window.
    pub since: DateTime<Utc>,
    pub engines: Vec<EngineState>,
    /// Sum of `attention` over engines: what needs a person now.
    pub attention_total: i64,
    pub failed_total: i64,
}

impl ExecutionCenterState {
    pub fn new(since: DateTime<Utc>, now: DateTime<Utc>, engines: Vec<EngineState>) -> Self {
        let attention_total = engines.iter().map(|e| e.attention).sum();
        let failed_total = engines.iter().map(|e| e.failed).sum();
        Self {
            generated_at: now,
            since,
            engines,
            attention_total,
            failed_total,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn item(id: &str, source: FeedSource, secs: i64, level: FeedLevel) -> FeedItem {
        FeedItem {
            id: id.into(),
            source,
            at: Utc.timestamp_opt(1_700_000_000 + secs, 0).unwrap(),
            kind: "k".into(),
            level,
            title: id.into(),
            message: None,
            status: None,
            run_id: None,
            goal_id: None,
            workflow_id: None,
            execution_id: None,
            payload: Value::Null,
        }
    }

    #[test]
    fn merges_sources_newest_first_and_pages() {
        let a = vec![
            item("a1", FeedSource::Workflow, 10, FeedLevel::Info),
            item("a2", FeedSource::Workflow, 4, FeedLevel::Info),
        ];
        let b = vec![
            item("b1", FeedSource::Goal, 8, FeedLevel::Error),
            item("b2", FeedSource::Goal, 2, FeedLevel::Info),
        ];
        let q = FeedQuery {
            limit: Some(3),
            ..Default::default()
        };
        let page = merge_feed(vec![a.clone(), b.clone()], &q);
        let ids: Vec<_> = page.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["a1", "b1", "a2"]);
        let q2 = FeedQuery {
            before: page.next_before,
            ..q
        };
        let page2 = merge_feed(vec![a, b], &q2);
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].id, "b2");
        assert!(page2.next_before.is_none());
    }

    #[test]
    fn pages_split_timestamp_ties_without_loss() {
        let parts = vec![vec![
            item("x", FeedSource::Goal, 9, FeedLevel::Info),
            item("y", FeedSource::Goal, 5, FeedLevel::Info),
            item("z", FeedSource::Goal, 5, FeedLevel::Info),
            item("w", FeedSource::Workflow, 5, FeedLevel::Info),
        ]];
        let mut q = FeedQuery {
            limit: Some(2),
            ..Default::default()
        };
        let mut ids = Vec::new();
        loop {
            let page = merge_feed(parts.clone(), &q);
            assert!(page.items.len() <= 2);
            ids.extend(page.items.iter().map(|i| i.id.clone()));
            match page.next_before {
                Some(b) => {
                    q.before = Some(b);
                    q.before_id = page.next_before_id;
                }
                None => break,
            }
        }
        assert_eq!(ids, ["x", "z", "y", "w"]);
    }

    #[test]
    fn cursor_without_id_is_strict() {
        let parts = vec![vec![
            item("y", FeedSource::Goal, 5, FeedLevel::Info),
            item("a", FeedSource::Goal, 4, FeedLevel::Info),
        ]];
        let q = FeedQuery {
            before: Some(Utc.timestamp_opt(1_700_000_005, 0).unwrap()),
            ..Default::default()
        };
        let ids: Vec<_> = merge_feed(parts, &q)
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["a"]);
    }

    #[test]
    fn filters_level_source_and_scope() {
        let parts = vec![vec![
            item("w", FeedSource::Workflow, 3, FeedLevel::Error),
            item("g", FeedSource::Goal, 2, FeedLevel::Warning),
            item("p", FeedSource::PythonTool, 1, FeedLevel::Info),
        ]];
        let q = FeedQuery {
            min_level: Some(FeedLevel::Warning),
            ..Default::default()
        };
        assert_eq!(merge_feed(parts.clone(), &q).items.len(), 2);
        let q = FeedQuery {
            sources: vec![FeedSource::PythonTool],
            ..Default::default()
        };
        assert_eq!(merge_feed(parts.clone(), &q).items[0].id, "p");
        let q = FeedQuery {
            run_id: Some(Uuid::nil()),
            ..Default::default()
        };
        let ids: Vec<_> = merge_feed(parts, &q)
            .items
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["g"]);
    }

    #[test]
    fn duplicate_ids_are_dropped_and_limit_clamped() {
        let parts = vec![
            vec![item("d", FeedSource::Goal, 1, FeedLevel::Info)],
            vec![item("d", FeedSource::Goal, 1, FeedLevel::Info)],
        ];
        assert_eq!(merge_feed(parts, &FeedQuery::default()).items.len(), 1);
        let q = FeedQuery {
            limit: Some(10_000),
            ..Default::default()
        };
        assert_eq!(q.effective_limit(), FEED_MAX_LIMIT);
        assert_eq!(
            FeedQuery {
                limit: Some(0),
                ..Default::default()
            }
            .effective_limit(),
            1
        );
    }

    #[test]
    fn partial_source_never_hides_unread_rows() {
        // Source "a" was read down to t=5 only; rows at t<=5 may be missing.
        let parts = vec![
            vec![
                item("a1", FeedSource::Goal, 9, FeedLevel::Error),
                item("a2", FeedSource::Goal, 5, FeedLevel::Error),
            ],
            vec![item("b1", FeedSource::Workflow, 3, FeedLevel::Error)],
        ];
        let q = FeedQuery {
            limit: Some(10),
            ..Default::default()
        };
        let h = Utc.timestamp_opt(1_700_000_005, 0).unwrap();
        let page = merge_feed_bounded(parts, &q, Some(h));
        let ids: Vec<_> = page.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["a1"]);
        assert_eq!(page.next_before, Some(page.items[0].at));
        assert_eq!(page.next_before_id.as_deref(), Some("a1"));

        // Nothing newer than the horizon: the cursor still moves to it, inclusive.
        let page = merge_feed_bounded(vec![], &q, Some(h));
        assert!(page.items.is_empty());
        let nb = page.next_before.unwrap();
        assert!(page.next_before_id.is_none());
        assert!(nb > h && h < nb && nb - h == chrono::Duration::nanoseconds(1));

        // No horizon and no overflow: last page.
        assert_eq!(merge_feed_bounded(vec![], &q, None).next_before, None);
    }

    #[test]
    fn classifies_levels() {
        assert_eq!(goal_audit_level("budget.exhausted", None), FeedLevel::Error);
        assert_eq!(goal_audit_level("replan.stop", None), FeedLevel::Error);
        assert_eq!(goal_audit_level("escalation", None), FeedLevel::Warning);
        assert_eq!(goal_audit_level("risk.deny", None), FeedLevel::Warning);
        assert_eq!(goal_audit_level("think", None), FeedLevel::Info);
        assert_eq!(
            goal_audit_level("act", Some("error: boom")),
            FeedLevel::Error
        );
        assert_eq!(workflow_level("failed"), FeedLevel::Error);
        assert_eq!(workflow_level("running"), FeedLevel::Info);
        assert_eq!(tool_call_level("failed", false), FeedLevel::Error);
        assert_eq!(tool_call_level("failed", true), FeedLevel::Warning);
        assert_eq!(tool_call_level("started", false), FeedLevel::Warning);
        assert_eq!(python_tool_level("success"), FeedLevel::Success);
        assert_eq!(python_tool_level("timeout"), FeedLevel::Error);
        assert_eq!(approval_level("pending"), FeedLevel::Warning);
        assert_eq!(FeedSource::parse("tool_call"), Some(FeedSource::ToolCall));
        assert_eq!(FeedSource::parse("nope"), None);
    }

    #[test]
    fn state_totals() {
        let now = Utc::now();
        let s = ExecutionCenterState::new(
            now,
            now,
            vec![
                EngineState {
                    attention: 2,
                    failed: 1,
                    ..Default::default()
                },
                EngineState {
                    attention: 1,
                    failed: 4,
                    ..Default::default()
                },
            ],
        );
        assert_eq!(s.attention_total, 3);
        assert_eq!(s.failed_total, 5);
    }
}
