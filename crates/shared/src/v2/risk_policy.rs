//! Unified risk policy: one place that combines capability budgets, autonomy
//! levels, approval requirements and tool risk metadata into a single
//! pre-execution decision. Used by the agent tick loop, approval replays and
//! workflow preflight so every execution path applies the same rules.

use super::capability::{CapabilityBudget, caps};
use super::goal_runtime::resolve_tool_alias;
use super::marketing::{AutonomyLevel, is_outbound_tool};
use super::node_contract::NodeKind;
use super::tool_registry::lookup_tool;

/// Marker prefix for errors that mean "a human must approve this first".
pub const NEEDS_APPROVAL_PREFIX: &str = "needs_approval:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskDecision {
    Allow,
    Deny(String),
    NeedsApproval { capability: String },
}

/// Inputs of a single risk evaluation.
#[derive(Debug, Clone)]
pub struct RiskRequest<'a> {
    pub type_id: &'a str,
    pub autonomy: AutonomyLevel,
    pub budget: &'a CapabilityBudget,
    /// Goal tool allowlist; `None` or empty means "any catalogued tool".
    pub allowlist: Option<&'a [String]>,
    pub require_approval: &'a [String],
    /// A daily spend cap is configured, so paid tools are gated.
    pub spend_gated: bool,
    /// A human already approved this exact call.
    pub approved: bool,
}

const PUBLISH_APPROVALS: &[&str] = &[
    caps::TELEGRAM_WRITE,
    "telegram.write",
    "publisher.telegram.send",
    "telegram.publish",
];

/// Approval list after applying the autonomy level: level 3+ drops publish
/// approvals but always keeps the hard (money / destructive) list.
pub fn effective_require_approval(require: &[String], level: AutonomyLevel) -> Vec<String> {
    let mut out: Vec<String> = require.to_vec();
    if level.allows_publish_without_approval() {
        out.retain(|c| !PUBLISH_APPROVALS.contains(&c.as_str()));
        for hard in AutonomyLevel::full_autonomous_require_approval() {
            if !out.contains(&hard) {
                out.push(hard);
            }
        }
    }
    out
}

/// Tool spends real money (ads, billing, payments).
pub fn is_spend_tool(type_id: &str) -> bool {
    let canonical = resolve_tool_alias(type_id);
    if let Some(d) = lookup_tool(canonical)
        && matches!(
            d.capability,
            caps::ADS_LAUNCH | caps::BILLING_WRITE | "payments"
        )
    {
        return true;
    }
    matches!(
        canonical,
        "ads.launch" | "billing.charge" | "payments" | "ads.spend"
    ) || canonical.contains("ads.")
        || canonical.contains("billing.")
}

/// Node kinds that only read or route data and never act on the outside world.
pub fn is_passive_kind(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Trigger
            | NodeKind::Data
            | NodeKind::Decision
            | NodeKind::Control
            | NodeKind::Debug
    )
}

/// True when `type_id` (or its alias) is on `list`. An empty list allows all.
/// A `tool.run:<name>` entry also admits the bare `tool.run` node.
pub fn allowlist_allows(list: &[String], type_id: &str) -> bool {
    if list.is_empty() {
        return true;
    }
    let canonical = resolve_tool_alias(type_id);
    list.iter().any(|t| {
        let entry = t.split_once(':').map_or(t.as_str(), |(base, _)| base);
        entry == type_id || entry == canonical || resolve_tool_alias(entry) == canonical
    })
}

/// Tool ids that run a named custom tool; the name is checked separately.
pub fn runs_named_tool(type_id: &str) -> bool {
    matches!(resolve_tool_alias(type_id), "tool.run" | "tool.test")
}

/// Name of the custom tool a `tool.run`/`tool.test` node or call targets.
pub fn named_tool_ref(config: &serde_json::Value) -> Option<&str> {
    ["tool_name", "name", "tool_id", "tool"]
        .iter()
        .find_map(|k| config.get(*k).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Checks a named custom-tool run against `list`. Entries of the form
/// `tool.run:<name>` restrict which custom tools may run; with none of them
/// any custom tool may run once `tool.run` itself is allowed.
pub fn allowlist_allows_named(list: &[String], name: &str) -> bool {
    let named: Vec<&str> = list
        .iter()
        .filter_map(|t| {
            let (base, n) = t.split_once(':')?;
            runs_named_tool(base).then_some(n.trim())
        })
        .collect();
    named.is_empty() || named.contains(&name)
}

/// The tool allowlists that bind one execution: one entry per goal whose
/// workflow this is. Every non-empty list must admit each acting node, so a
/// workflow started from a goal (directly, by trigger, or nested through
/// `workflow.run`/`tool.run`) can not reach tools the goal did not grant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolScope {
    allowlists: Vec<(String, Vec<String>)>,
}

impl ToolScope {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a goal's allowlist; an empty list adds no restriction.
    pub fn push(&mut self, owner: impl Into<String>, list: Vec<String>) {
        if !list.is_empty() {
            self.allowlists.push((owner.into(), list));
        }
    }

    pub fn with(mut self, owner: impl Into<String>, list: Vec<String>) -> Self {
        self.push(owner, list);
        self
    }

    /// No restriction at all.
    pub fn is_empty(&self) -> bool {
        self.allowlists.is_empty()
    }

    pub fn merge(&mut self, other: &ToolScope) {
        for (o, l) in &other.allowlists {
            if !self.allowlists.iter().any(|(eo, el)| eo == o && el == l) {
                self.allowlists.push((o.clone(), l.clone()));
            }
        }
    }

    /// Checks one node before it runs. Passive nodes (triggers, data,
    /// routing, debug) never act and are always allowed; unknown ids are
    /// checked like any other so they can not slip through.
    pub fn check_node(&self, type_id: &str, config: &serde_json::Value) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        let canonical = resolve_tool_alias(type_id);
        if lookup_tool(canonical).is_some_and(|d| is_passive_kind(d.kind)) {
            return Ok(());
        }
        for (owner, list) in &self.allowlists {
            if !allowlist_allows(list, type_id) {
                return Err(format!(
                    "tool `{type_id}` is not in the allowlist of goal {owner}"
                ));
            }
            if runs_named_tool(type_id) {
                let Some(name) = named_tool_ref(config) else {
                    return Err(format!(
                        "`{type_id}` without a tool name can not be checked"
                    ));
                };
                if !allowlist_allows_named(list, name) {
                    return Err(format!(
                        "custom tool `{name}` is not in the allowlist of goal {owner}"
                    ));
                }
            }
        }
        Ok(())
    }
}

pub fn evaluate(req: &RiskRequest<'_>) -> RiskDecision {
    let decision = evaluate_raw(req);
    match decision {
        RiskDecision::NeedsApproval { .. } if req.approved => RiskDecision::Allow,
        other => other,
    }
}

fn evaluate_raw(req: &RiskRequest<'_>) -> RiskDecision {
    let canonical = resolve_tool_alias(req.type_id);

    if req.autonomy.observe_only() && is_outbound_tool(canonical) {
        return RiskDecision::Deny(format!(
            "autonomy level {} forbids outbound/publish tools",
            req.autonomy.0
        ));
    }

    let Some(descriptor) = lookup_tool(canonical) else {
        return RiskDecision::Deny(format!("unregistered tool `{}`", req.type_id));
    };
    if !descriptor.available {
        return RiskDecision::Deny(format!("tool `{}` has no executor", req.type_id));
    }

    let cap = descriptor.capability;
    if !req.budget.allows(cap) {
        return RiskDecision::Deny(format!("capability `{cap}` not allowed"));
    }

    if let Some(list) = req.allowlist
        && !allowlist_allows(list, req.type_id)
    {
        return RiskDecision::Deny(format!(
            "tool `{}` is not in the goal allowlist",
            req.type_id
        ));
    }

    let require = effective_require_approval(req.require_approval, req.autonomy);

    if req.spend_gated && is_spend_tool(canonical) && require.iter().all(|c| c != "payments") {
        return RiskDecision::NeedsApproval {
            capability: "payments".into(),
        };
    }

    if require
        .iter()
        .any(|c| c == cap || c == req.type_id || c == canonical)
    {
        return RiskDecision::NeedsApproval {
            capability: cap.into(),
        };
    }

    if descriptor.irreversible {
        return RiskDecision::NeedsApproval {
            capability: "irreversible".into(),
        };
    }

    RiskDecision::Allow
}

/// Error text that asks the caller to queue an approval for `capability`.
pub fn needs_approval_error(capability: &str, detail: &str) -> String {
    format!("{NEEDS_APPROVAL_PREFIX}{capability}:{detail}")
}

/// Capability from an error produced by [`needs_approval_error`].
pub fn parse_needs_approval(err: &str) -> Option<String> {
    let rest = err.strip_prefix(NEEDS_APPROVAL_PREFIX)?;
    let cap = rest.split(':').next().unwrap_or_default().trim();
    // Capabilities may contain dots but never colons; empty is malformed.
    if cap.is_empty() {
        None
    } else {
        Some(cap.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> CapabilityBudget {
        CapabilityBudget::default()
            .grant(caps::WEB_SEARCH)
            .grant(caps::TELEGRAM_WRITE)
            .grant(caps::GITHUB_WRITE)
    }

    fn req<'a>(
        type_id: &'a str,
        budget: &'a CapabilityBudget,
        require: &'a [String],
        level: u8,
    ) -> RiskRequest<'a> {
        RiskRequest {
            type_id,
            autonomy: AutonomyLevel(level),
            budget,
            allowlist: None,
            require_approval: require,
            spend_gated: false,
            approved: false,
        }
    }

    #[test]
    fn level3_drops_publish_keeps_hard_list() {
        let req = vec![caps::TELEGRAM_WRITE.to_string(), "telegram.publish".into()];
        let out = effective_require_approval(&req, AutonomyLevel(3));
        assert!(
            !out.iter()
                .any(|c| c == caps::TELEGRAM_WRITE || c == "telegram.publish")
        );
        assert!(out.iter().any(|c| c == "payments"));
        assert!(out.iter().any(|c| c == caps::ADS_LAUNCH));
        let low = effective_require_approval(&req, AutonomyLevel(2));
        assert_eq!(low, req);
    }

    #[test]
    fn deny_beats_approval() {
        let b = CapabilityBudget::default().grant(caps::WEB_SEARCH);
        let mut r = req("telegram.user.send_message", &b, &[], 2);
        r.approved = true;
        assert!(matches!(evaluate(&r), RiskDecision::Deny(_)));
    }

    #[test]
    fn approval_turns_needs_approval_into_allow() {
        let b = budget();
        let require = vec![caps::TELEGRAM_WRITE.to_string()];
        let mut r = req("telegram.user.send_message", &b, &require, 2);
        assert!(matches!(evaluate(&r), RiskDecision::NeedsApproval { .. }));
        r.approved = true;
        assert_eq!(evaluate(&r), RiskDecision::Allow);
    }

    #[test]
    fn observe_only_denies_outbound_even_if_approved() {
        let b = budget();
        let mut r = req("telegram.user.send_message", &b, &[], 1);
        r.approved = true;
        assert!(matches!(evaluate(&r), RiskDecision::Deny(m) if m.contains("autonomy level 1")));
    }

    #[test]
    fn irreversible_needs_approval_at_any_level() {
        let b = budget();
        for level in 1..=4 {
            let r = req("projecthub.command", &b, &[], level);
            assert_eq!(
                evaluate(&r),
                RiskDecision::NeedsApproval {
                    capability: "irreversible".into()
                }
            );
        }
    }

    #[test]
    fn allowlist_respects_aliases() {
        let b = budget();
        let list = vec!["publisher.telegram.send".to_string()];
        let mut r = req("telegram.publish", &b, &[], 3);
        r.allowlist = Some(&list);
        assert_eq!(evaluate(&r), RiskDecision::Allow);
        let mut r = req("web.search", &b, &[], 3);
        r.allowlist = Some(&list);
        assert!(matches!(evaluate(&r), RiskDecision::Deny(m) if m.contains("allowlist")));
    }

    #[test]
    fn scope_checks_every_goal_and_named_tools() {
        let empty = ToolScope::new().with("g0", vec![]);
        assert!(empty.is_empty());
        assert!(
            empty
                .check_node("shell.exec", &serde_json::json!({}))
                .is_ok()
        );

        let scope = ToolScope::new()
            .with("g1", vec!["web.search".into(), "tool.run:summarize".into()])
            .with("g2", vec!["web.search".into(), "tool.run".into()]);
        assert!(
            scope
                .check_node("web.search", &serde_json::json!({}))
                .is_ok()
        );
        // Passive routing nodes never act.
        assert!(
            scope
                .check_node("trigger.manual", &serde_json::json!({}))
                .is_ok()
        );
        let e = scope
            .check_node("http.request", &serde_json::json!({}))
            .unwrap_err();
        assert!(e.contains("g1"), "{e}");
        assert!(
            scope
                .check_node("tool.run", &serde_json::json!({"tool_name": "summarize"}))
                .is_ok()
        );
        // Alias of tool.run is checked the same way.
        let e = scope
            .check_node("python.run", &serde_json::json!({"name": "exfiltrate"}))
            .unwrap_err();
        assert!(e.contains("exfiltrate"), "{e}");
        assert!(
            scope
                .check_node("tool.run", &serde_json::json!({}))
                .is_err()
        );
        // A goal that does not list tool.run at all denies it even if another allows it.
        let only_g2 = ToolScope::new()
            .with("g2", vec!["tool.run".into()])
            .with("g3", vec!["web.search".into()]);
        assert!(
            only_g2
                .check_node("tool.run", &serde_json::json!({"name": "x"}))
                .is_err()
        );
    }

    #[test]
    fn named_entry_admits_bare_tool_run_in_evaluate() {
        let b = budget();
        let list = vec!["tool.run:summarize".to_string()];
        assert!(allowlist_allows(&list, "tool.run"));
        assert!(allowlist_allows(&list, "run_tool"));
        assert!(!allowlist_allows(&list, "tool.create"));
        assert!(allowlist_allows_named(&list, "summarize"));
        assert!(!allowlist_allows_named(&list, "other"));
        assert!(allowlist_allows_named(&["tool.run".to_string()], "other"));
        let mut r = req("web.search", &b, &[], 3);
        r.allowlist = Some(&list);
        assert!(matches!(evaluate(&r), RiskDecision::Deny(m) if m.contains("allowlist")));
    }

    #[test]
    fn unknown_tool_fails_closed() {
        let b = budget();
        let mut r = req("nope.nothing", &b, &[], 4);
        r.approved = true;
        assert!(matches!(evaluate(&r), RiskDecision::Deny(_)));
    }

    #[test]
    fn needs_approval_marker_roundtrip() {
        let e = needs_approval_error("telegram.write", "node `n1` telegram.publish");
        assert_eq!(parse_needs_approval(&e).as_deref(), Some("telegram.write"));
        assert_eq!(parse_needs_approval("boom"), None);
        assert_eq!(parse_needs_approval("needs_approval::x"), None);
    }

    #[test]
    fn spend_tools_detected_by_capability() {
        assert!(is_spend_tool("ads.launch"));
        assert!(!is_spend_tool("web.search"));
    }
}
