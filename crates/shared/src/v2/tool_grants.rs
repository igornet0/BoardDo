//! Who may run a custom Python tool, how often, and on what schedule.
//!
//! The owner (principal [`OWNER_PRINCIPAL`]) may run any ACTIVE tool. Every
//! other principal — the agent runtime, a workflow, a schedule — needs a live
//! [`ToolGrant`] for a tool whose version asks for any sandbox permission or
//! that an agent wrote. The decision functions here are pure so the policy is
//! unit-testable; storage enforces the budgets atomically.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{ToolOrigin, ToolPermissions};

/// The human owner / UI. Never usable as the principal of a schedule.
pub const OWNER_PRINCIPAL: &str = "user";
/// Principal used by the goal/agent runtime.
pub const AGENT_PRINCIPAL: &str = "agent";
/// Default principal of schedules.
pub const SCHEDULE_PRINCIPAL: &str = "schedule";
/// Schedules are disabled after this many failed runs in a row.
pub const SCHEDULE_MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// Shortest allowed schedule interval.
pub const SCHEDULE_MIN_INTERVAL_SECS: u64 = 60;

/// Principal of a workflow node run.
pub fn workflow_principal(workflow_id: Uuid) -> String {
    format!("workflow:{workflow_id}")
}

/// Principals are short identifiers: `user`, `agent`, `schedule`, `workflow:<uuid>`.
pub fn validate_principal(p: &str) -> Result<(), String> {
    if p.is_empty() || p.len() > 128 {
        return Err("principal must be 1..=128 characters".into());
    }
    if !p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'))
    {
        return Err("principal may contain only [A-Za-z0-9:._-]".into());
    }
    Ok(())
}

/// What a grant lets its principal do with the tool besides running it.
/// `executor` may run; `editor` may also publish new versions; `owner` may
/// also delete the tool and manage its grants.
pub const GRANT_ROLE_EXECUTOR: &str = "executor";
pub const GRANT_ROLE_EDITOR: &str = "editor";
pub const GRANT_ROLE_OWNER: &str = "owner";

pub fn default_grant_role() -> String {
    GRANT_ROLE_EXECUTOR.to_string()
}

pub fn validate_grant_role(role: &str) -> Result<(), String> {
    match role {
        GRANT_ROLE_EXECUTOR | GRANT_ROLE_EDITOR | GRANT_ROLE_OWNER => Ok(()),
        other => Err(format!(
            "unknown grant role `{other}` (executor|editor|owner)"
        )),
    }
}

/// Management rights a role carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAction {
    /// Publish a new version (`update_tool`).
    Edit,
    /// Delete the tool, create or revoke its grants.
    Administer,
}

pub fn role_allows(role: &str, action: ToolAction) -> bool {
    match action {
        ToolAction::Edit => matches!(role, GRANT_ROLE_EDITOR | GRANT_ROLE_OWNER),
        ToolAction::Administer => role == GRANT_ROLE_OWNER,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolGrant {
    pub id: Uuid,
    pub tool_id: Uuid,
    pub principal: String,
    /// `executor` | `editor` | `owner`; see [`role_allows`].
    #[serde(default = "default_grant_role")]
    pub role: String,
    /// Upper bound of sandbox permissions the principal may use with this tool.
    pub permissions: ToolPermissions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs_per_day: Option<u32>,
    /// Sandbox wall time per rolling 24h; running calls count at their timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms_per_day: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

impl ToolGrant {
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|e| e > now)
    }
}

/// Who changed a tool, what and when (create / update / delete / grant / revoke).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolAuditEntry {
    pub id: Uuid,
    pub tool_id: Uuid,
    pub tool_name: String,
    /// Authenticated principal that made the change.
    pub actor: String,
    /// `create` | `update` | `update_failed` | `delete` | `grant` | `revoke`.
    pub action: String,
    pub version: Option<u32>,
    #[serde(default)]
    pub summary: Value,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateToolGrantRequest {
    pub principal: String,
    /// Default `executor`.
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub permissions: ToolPermissions,
    #[serde(default)]
    pub max_runs_per_day: Option<u32>,
    #[serde(default)]
    pub max_duration_ms_per_day: Option<u64>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchedule {
    pub id: Uuid,
    pub tool_id: Uuid,
    pub principal: String,
    pub input: Value,
    pub interval_secs: u64,
    pub next_run_at: DateTime<Utc>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_execution_id: Option<Uuid>,
    pub consecutive_failures: u32,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateToolScheduleRequest {
    /// Tool name or id.
    pub tool: String,
    #[serde(default)]
    pub principal: Option<String>,
    #[serde(default)]
    pub input: Value,
    pub interval_secs: u64,
    /// First run; defaults to now.
    #[serde(default)]
    pub start_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateToolScheduleRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub interval_secs: Option<u64>,
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub next_run_at: Option<DateTime<Utc>>,
}

pub fn validate_interval(secs: u64) -> Result<(), String> {
    if secs < SCHEDULE_MIN_INTERVAL_SECS {
        return Err(format!(
            "interval_secs must be at least {SCHEDULE_MIN_INTERVAL_SECS}"
        ));
    }
    if secs > 366 * 24 * 3600 {
        return Err("interval_secs must be at most one year".into());
    }
    Ok(())
}

/// A tool needs an explicit grant for non-owner principals when its code may
/// touch anything outside the sandbox or was written by an agent.
pub fn requires_grant(perms: &ToolPermissions, origin: ToolOrigin) -> bool {
    origin == ToolOrigin::Agent
        || perms.network
        || perms.filesystem_read
        || perms.filesystem_write
        || perms.shell
        || perms.database
}

/// Every permission the version asks for is within the grant.
pub fn permissions_cover(granted: &ToolPermissions, needed: &ToolPermissions) -> bool {
    (!needed.network || granted.network)
        && (!needed.filesystem_read || granted.filesystem_read)
        && (!needed.filesystem_write || granted.filesystem_write)
        && (!needed.shell || granted.shell)
        && (!needed.database || granted.database)
}

/// Why a principal may (not) run a tool version.
#[derive(Debug, Clone, PartialEq)]
pub enum GrantDecision {
    /// Owner, or an unprivileged tool without a grant.
    Allowed,
    /// Allowed through this grant; its budgets apply.
    Granted(Uuid),
    Denied(String),
}

/// Picks the grant that authorises `principal` for a version.
/// `grants` are the grants of this tool for this principal (any state).
pub fn decide_grant(
    principal: &str,
    perms: &ToolPermissions,
    origin: ToolOrigin,
    grants: &[ToolGrant],
    now: DateTime<Utc>,
) -> GrantDecision {
    if principal == OWNER_PRINCIPAL {
        return GrantDecision::Allowed;
    }
    let live: Vec<&ToolGrant> = grants
        .iter()
        .filter(|g| g.principal == principal && g.is_live(now))
        .collect();
    if let Some(g) = live
        .iter()
        .find(|g| permissions_cover(&g.permissions, perms))
    {
        return GrantDecision::Granted(g.id);
    }
    if !requires_grant(perms, origin) {
        return GrantDecision::Allowed;
    }
    if live.is_empty() {
        GrantDecision::Denied(format!(
            "principal `{principal}` has no live grant for this tool"
        ))
    } else {
        GrantDecision::Denied(format!(
            "grant of `{principal}` does not cover the permissions of the active version"
        ))
    }
}

/// Next slot after a run at `slot`: no catch-up bursts after downtime.
pub fn next_slot(slot: DateTime<Utc>, interval_secs: u64, now: DateTime<Utc>) -> DateTime<Utc> {
    let next = slot + chrono::Duration::seconds(interval_secs as i64);
    if next <= now {
        now + chrono::Duration::seconds(interval_secs as i64)
    } else {
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn grant(principal: &str, perms: ToolPermissions) -> ToolGrant {
        ToolGrant {
            id: Uuid::now_v7(),
            tool_id: Uuid::now_v7(),
            principal: principal.into(),
            role: default_grant_role(),
            permissions: perms,
            max_runs_per_day: None,
            max_duration_ms_per_day: None,
            expires_at: None,
            revoked_at: None,
            created_by: "user".into(),
            created_at: Utc::now(),
        }
    }

    fn net() -> ToolPermissions {
        ToolPermissions {
            network: true,
            ..Default::default()
        }
    }

    #[test]
    fn elevated_by_permission_or_agent_origin() {
        assert!(!requires_grant(
            &ToolPermissions::locked_down(),
            ToolOrigin::User
        ));
        assert!(requires_grant(
            &ToolPermissions::locked_down(),
            ToolOrigin::Agent
        ));
        assert!(requires_grant(&net(), ToolOrigin::User));
        let shell = ToolPermissions {
            shell: true,
            ..Default::default()
        };
        assert!(requires_grant(&shell, ToolOrigin::System));
    }

    #[test]
    fn cover_requires_every_needed_flag() {
        assert!(permissions_cover(&net(), &ToolPermissions::default()));
        assert!(permissions_cover(&net(), &net()));
        assert!(!permissions_cover(&ToolPermissions::default(), &net()));
        let both = ToolPermissions {
            network: true,
            database: true,
            ..Default::default()
        };
        assert!(!permissions_cover(&net(), &both));
        assert!(permissions_cover(&both, &net()));
    }

    #[test]
    fn owner_always_allowed() {
        assert_eq!(
            decide_grant("user", &net(), ToolOrigin::Agent, &[], Utc::now()),
            GrantDecision::Allowed
        );
    }

    #[test]
    fn non_owner_denied_without_grant_fail_closed() {
        let d = decide_grant("agent", &net(), ToolOrigin::User, &[], Utc::now());
        assert!(matches!(d, GrantDecision::Denied(_)));
        let d = decide_grant(
            "agent",
            &ToolPermissions::default(),
            ToolOrigin::Agent,
            &[],
            Utc::now(),
        );
        assert!(matches!(d, GrantDecision::Denied(_)));
    }

    #[test]
    fn unprivileged_tool_needs_no_grant_but_uses_one_if_present() {
        let now = Utc::now();
        let p = ToolPermissions::default();
        assert_eq!(
            decide_grant("agent", &p, ToolOrigin::User, &[], now),
            GrantDecision::Allowed
        );
        let g = grant("agent", p.clone());
        assert_eq!(
            decide_grant("agent", &p, ToolOrigin::User, std::slice::from_ref(&g), now),
            GrantDecision::Granted(g.id)
        );
    }

    #[test]
    fn revoked_expired_foreign_or_narrow_grants_deny() {
        let now = Utc::now();
        let mut revoked = grant("agent", net());
        revoked.revoked_at = Some(now);
        let mut expired = grant("agent", net());
        expired.expires_at = Some(now - Duration::seconds(1));
        let foreign = grant("workflow:x", net());
        for g in [revoked, expired, foreign] {
            assert!(matches!(
                decide_grant("agent", &net(), ToolOrigin::User, &[g], now),
                GrantDecision::Denied(_)
            ));
        }
        let narrow = grant("agent", ToolPermissions::default());
        match decide_grant("agent", &net(), ToolOrigin::User, &[narrow], now) {
            GrantDecision::Denied(r) => assert!(r.contains("does not cover")),
            other => panic!("{other:?}"),
        }
        let mut future = grant("agent", net());
        future.expires_at = Some(now + Duration::hours(1));
        assert!(matches!(
            decide_grant("agent", &net(), ToolOrigin::User, &[future], now),
            GrantDecision::Granted(_)
        ));
    }

    #[test]
    fn next_slot_skips_missed_runs() {
        let now = Utc::now();
        let slot = now - Duration::seconds(30);
        assert_eq!(next_slot(slot, 60, now), slot + Duration::seconds(60));
        let old = now - Duration::hours(5);
        assert_eq!(next_slot(old, 60, now), now + Duration::seconds(60));
    }

    #[test]
    fn principal_and_interval_validation() {
        assert!(validate_principal("workflow:0190-ab").is_ok());
        assert!(validate_principal("").is_err());
        assert!(validate_principal("a b").is_err());
        assert!(validate_interval(59).is_err());
        assert!(validate_interval(60).is_ok());
    }
}
