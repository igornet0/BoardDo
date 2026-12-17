//! Execution Center API — one feed over every engine plus per-engine state.

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use boarddo_shared::v2::{ExecutionCenterState, FeedLevel, FeedPage, FeedQuery, FeedSource};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::state::SharedState;

type ApiError = (StatusCode, String);
type ApiResult<T> = Result<Json<T>, ApiError>;

const DEFAULT_STATE_HOURS: i64 = 24;
const MAX_STATE_HOURS: i64 = 24 * 90;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/execution-center/feed", get(feed))
        .route("/execution-center/state", get(engine_state))
}

/// Query-string form of [`FeedQuery`]: `sources` is comma-separated and
/// `min_level` a plain string so unknown values are rejected with 400
/// instead of being silently dropped.
#[derive(Debug, Default, Deserialize)]
struct FeedParams {
    sources: Option<String>,
    min_level: Option<String>,
    run_id: Option<Uuid>,
    workflow_id: Option<Uuid>,
    before: Option<DateTime<Utc>>,
    before_id: Option<String>,
    limit: Option<usize>,
}

fn bad(msg: String) -> ApiError {
    (StatusCode::BAD_REQUEST, msg)
}

impl FeedParams {
    fn query(self) -> Result<FeedQuery, ApiError> {
        let mut sources = Vec::new();
        for s in self.sources.iter().flat_map(|s| s.split(',')) {
            let s = s.trim();
            if s.is_empty() {
                continue;
            }
            let src = FeedSource::parse(s).ok_or_else(|| bad(format!("unknown source `{s}`")))?;
            if !sources.contains(&src) {
                sources.push(src);
            }
        }
        let min_level = match self.min_level.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(l) => Some(
                serde_json::from_value::<FeedLevel>(serde_json::Value::String(l.to_string()))
                    .map_err(|_| bad(format!("unknown level `{l}`")))?,
            ),
        };
        if self.before_id.is_some() && self.before.is_none() {
            return Err(bad("`before_id` requires `before`".into()));
        }
        Ok(FeedQuery {
            sources,
            min_level,
            run_id: self.run_id,
            workflow_id: self.workflow_id,
            before: self.before,
            before_id: self.before_id,
            limit: self.limit,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct StateParams {
    since_hours: Option<i64>,
}

fn internal(e: anyhow::Error) -> ApiError {
    tracing::error!(error = %e, "internal error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal server error".to_string(),
    )
}

async fn feed(
    State(state): State<SharedState>,
    Query(p): Query<FeedParams>,
) -> ApiResult<FeedPage> {
    let q = p.query()?;
    let page = state.storage.execution_feed(&q).await.map_err(internal)?;
    Ok(Json(page))
}

/// Per-engine counters; finished work covers the last `since_hours`
/// (default 24, at most 90 days).
async fn engine_state(
    State(state): State<SharedState>,
    Query(p): Query<StateParams>,
) -> ApiResult<ExecutionCenterState> {
    let hours = p.since_hours.unwrap_or(DEFAULT_STATE_HOURS);
    if !(1..=MAX_STATE_HOURS).contains(&hours) {
        return Err(bad(format!(
            "since_hours must be within 1..={MAX_STATE_HOURS}"
        )));
    }
    let now = Utc::now();
    let s = state
        .storage
        .execution_center_state(now - Duration::hours(hours), now)
        .await
        .map_err(internal)?;
    Ok(Json(s))
}

#[cfg(test)]
mod tests {
    use reqwest::Method;
    use serde_json::json;

    use super::*;
    use crate::objectives::tests::{OWNER_TEST_TOKEN, authed_client, call, serve_api, test_state};

    /// A workflow with one failed and one completed execution, `mins_ago`
    /// apart from now.
    async fn seed(state: &SharedState) -> Uuid {
        let wf = Uuid::now_v7();
        let ts = |m: i64| (Utc::now() - Duration::minutes(m)).to_rfc3339();
        sqlx::query(
            "INSERT INTO workflows (id, name, description, version, status, definition, created_at, updated_at)
             VALUES (?, 'Sync', '', 1, 'active', '{}', ?, ?)",
        )
        .bind(wf.to_string())
        .bind(ts(30))
        .bind(ts(30))
        .execute(state.storage.pool())
        .await
        .unwrap();
        for (status, err, m) in [("failed", Some("boom"), 20), ("completed", None, 10)] {
            sqlx::query(
                "INSERT INTO executions (id, workflow_id, workflow_version, status, trigger_type, error, started_at, finished_at)
                 VALUES (?, ?, 1, ?, 'manual', ?, ?, ?)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(wf.to_string())
            .bind(status)
            .bind(err)
            .bind(ts(m + 1))
            .bind(ts(m))
            .execute(state.storage.pool())
            .await
            .unwrap();
        }
        wf
    }

    async fn status(c: &reqwest::Client, url: String) -> StatusCode {
        StatusCode::from_u16(c.get(url).send().await.unwrap().status().as_u16()).unwrap()
    }

    #[tokio::test]
    async fn feed_filters_pages_and_rejects_unknown_values() {
        let state = test_state().await;
        let wf = seed(&state).await;
        let api = serve_api(state).await;
        let c = authed_client(OWNER_TEST_TOKEN);

        for bad in [
            "sources=workflow,bogus",
            "min_level=fatal",
            "before_id=workflow:x",
            "run_id=not-a-uuid",
        ] {
            assert_eq!(
                status(&c, format!("{api}/execution-center/feed?{bad}")).await,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }

        let all = call(
            &c,
            Method::GET,
            format!("{api}/execution-center/feed?sources=workflow"),
            json!(null),
        )
        .await;
        let items = all["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "{all}");
        assert!(items.iter().all(|i| i["source"] == "workflow"));
        assert_eq!(items[0]["level"], "success");
        assert_eq!(items[1]["level"], "error");

        let errs = call(
            &c,
            Method::GET,
            format!("{api}/execution-center/feed?min_level=error&workflow_id={wf}"),
            json!(null),
        )
        .await;
        let errs = errs["items"].as_array().unwrap();
        assert!(!errs.is_empty());
        assert!(errs.iter().all(|i| i["level"] == "error"));

        // Page of one, then follow the composite cursor: nothing lost or repeated.
        let p1 = call(
            &c,
            Method::GET,
            format!("{api}/execution-center/feed?sources=workflow&limit=1"),
            json!(null),
        )
        .await;
        let before = p1["next_before"].as_str().expect("more pages").to_string();
        let before_id = p1["next_before_id"].as_str().unwrap().to_string();
        let mut u = reqwest::Url::parse(&format!("{api}/execution-center/feed")).unwrap();
        u.query_pairs_mut()
            .append_pair("sources", "workflow")
            .append_pair("limit", "1")
            .append_pair("before", &before)
            .append_pair("before_id", &before_id);
        let p2 = call(&c, Method::GET, u.to_string(), json!(null)).await;
        assert_eq!(p2["items"].as_array().unwrap().len(), 1);
        assert_ne!(p1["items"][0]["id"], p2["items"][0]["id"]);
        assert_eq!(p2["items"][0]["id"], items[1]["id"]);
    }

    #[tokio::test]
    async fn state_counts_engines_and_bounds_window() {
        let state = test_state().await;
        seed(&state).await;
        let api = serve_api(state).await;
        let c = authed_client(OWNER_TEST_TOKEN);

        for bad in ["0", "-5", "100000"] {
            assert_eq!(
                status(
                    &c,
                    format!("{api}/execution-center/state?since_hours={bad}")
                )
                .await,
                StatusCode::BAD_REQUEST
            );
        }
        let s = call(
            &c,
            Method::GET,
            format!("{api}/execution-center/state"),
            json!(null),
        )
        .await;
        let wf = s["engines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["source"] == "workflow")
            .expect("workflow engine");
        assert_eq!(wf["failed"], 1, "{s}");
        assert_eq!(wf["succeeded"], 1, "{s}");
        assert!(s["failed_total"].as_i64().unwrap() >= 1);
    }
}
