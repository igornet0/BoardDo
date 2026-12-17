mod agent;
mod alertwim;
mod analytics;
mod browser;
mod connections;
mod execution_center;
mod executions;
pub(crate) mod goals;
mod health;
mod ingress;
mod journal;
mod ledger;
mod media;
mod notes;
mod objectives;
mod outreach;
mod projecthub;
pub(crate) mod run;
mod runtime;
mod sales;
mod telegram;
mod tools;
mod webhooks;
mod websockets;
mod workflows;

use axum::Router;
use axum::routing::{get, post, put};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::auth::require_auth;
use crate::state::SharedState;

/// Build the API router.
///
/// Every route requires `Authorization: Bearer <token>` (or
/// `X-BoardDo-Token`) except:
/// - `/api/health`
/// - `/api/webhooks/{workflow_id}` (per-workflow webhook secret)
/// - `/api/outreach/webhook/{connection_id}` (per-connection Telegram secret)
/// - `/ws*` (token via `?token=` or `Sec-WebSocket-Protocol: boarddo.<token>`)
pub fn router(state: SharedState) -> Router {
    let cors = cors_layer(&state);

    let guard = |r: Router<SharedState>| {
        r.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ))
    };

    let public = Router::new()
        .route("/api/health", get(health::health))
        .route("/api/webhooks/{workflow_id}", post(webhooks::webhook))
        .nest("/api", outreach::public_router());

    let protected = guard(
        Router::new()
            .route("/api/browser/status", get(browser::status))
            .route("/api/browser/stop", post(browser::stop))
            .route("/api/browser/solve", post(browser::solve))
            .route(
                "/api/workflows",
                get(workflows::list).post(workflows::create),
            )
            .route(
                "/api/workflows/{id}",
                get(workflows::get)
                    .put(workflows::update)
                    .delete(workflows::delete),
            )
            .route("/api/workflows/{id}/validate", post(workflows::validate))
            .route(
                "/api/workflows/{id}/run",
                post(workflows::run).layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    crate::api::run::rate_limit_run,
                )),
            )
            .route("/api/runtimes", get(runtime::list))
            .route("/api/workflows/{id}/runtime", get(runtime::get))
            .route("/api/workflows/{id}/runtime/start", post(runtime::start))
            .route("/api/workflows/{id}/runtime/stop", post(runtime::stop))
            .route("/api/workflows/{id}/runtime/reload", post(runtime::reload))
            .route(
                "/api/workflows/{id}/schedules",
                get(workflows::list_schedules),
            )
            .route(
                "/api/connections",
                get(connections::list).post(connections::create),
            )
            .route(
                "/api/connections/{id}",
                get(connections::get)
                    .put(connections::update)
                    .delete(connections::delete),
            )
            .route(
                "/api/connections/{id}/test",
                post(connections::test).layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    crate::api::run::rate_limit_connection_test,
                )),
            )
            .route(
                "/api/channels",
                get(ingress::list_channels).post(ingress::create_channel),
            )
            .route(
                "/api/channels/{id}",
                get(ingress::get_channel)
                    .put(ingress::update_channel)
                    .delete(ingress::delete_channel),
            )
            .route(
                "/api/streams",
                get(ingress::list_streams).post(ingress::create_stream),
            )
            .route(
                "/api/streams/{id}",
                get(ingress::get_stream)
                    .put(ingress::update_stream)
                    .delete(ingress::delete_stream),
            )
            .route(
                "/api/triggers",
                get(ingress::list_triggers).post(ingress::create_trigger),
            )
            .route(
                "/api/triggers/{id}",
                get(ingress::get_trigger)
                    .put(ingress::update_trigger)
                    .delete(ingress::delete_trigger),
            )
            .route(
                "/api/telegram/accounts",
                get(telegram::list_accounts).post(telegram::create_account),
            )
            .route(
                "/api/telegram/accounts/{id}",
                get(telegram::get_account).delete(telegram::delete_account),
            )
            .route(
                "/api/telegram/accounts/{id}/start",
                post(telegram::start_account),
            )
            .route(
                "/api/telegram/accounts/{id}/stop",
                post(telegram::stop_account),
            )
            .route(
                "/api/telegram/accounts/{id}/connect",
                post(telegram::connect_account),
            )
            .route(
                "/api/telegram/accounts/{id}/disconnect",
                post(telegram::disconnect_account),
            )
            .route(
                "/api/telegram/accounts/{id}/status",
                get(telegram::account_status),
            )
            .route(
                "/api/telegram/accounts/{id}/auth/phone",
                post(telegram::submit_phone),
            )
            .route(
                "/api/telegram/accounts/{id}/auth/code",
                post(telegram::submit_code),
            )
            .route(
                "/api/telegram/accounts/{id}/auth/password",
                post(telegram::submit_password),
            )
            .route(
                "/api/telegram/accounts/{id}/chats",
                get(telegram::list_chats),
            )
            .route(
                "/api/telegram/accounts/{id}/chats/search",
                get(telegram::search_chats),
            )
            .route("/api/telegram/capabilities", get(telegram::capabilities))
            .route(
                "/api/telegram/accounts/{id}/chats/{chat_id}",
                get(telegram::get_chat),
            )
            .route(
                "/api/telegram/accounts/{id}/messages",
                get(telegram::list_messages),
            )
            .route(
                "/api/telegram/accounts/{id}/messages/send",
                post(telegram::send_message),
            )
            .route(
                "/api/telegram/accounts/{id}/permissions",
                put(telegram::update_permissions),
            )
            .route(
                "/api/telegram/accounts/{id}/simulate/message",
                post(telegram::simulate_message),
            )
            .route("/api/telegram/audit", get(telegram::list_audit))
            .route("/api/executions", get(executions::list))
            .route(
                "/api/executions/changelogs",
                get(executions::list_changelogs),
            )
            .route("/api/executions/{id}", get(executions::get))
            .route("/api/executions/{id}/nodes", get(executions::nodes))
            .route("/api/executions/{id}/changelog", get(executions::changelog))
            .merge(
                Router::new()
                    .route("/api/tools", get(tools::list).post(tools::create))
                    .route("/api/tools/catalog", get(tools::catalog))
                    .route("/api/tools/find", get(tools::find))
                    .route("/api/tools/generate", post(tools::generate))
                    .route(
                        "/api/tools/runtime",
                        get(tools::runtime).put(tools::set_runtime),
                    )
                    .route("/api/tools/runtime/venv", post(tools::create_venv))
                    .route(
                        "/api/tools/schedules",
                        get(tools::list_schedules).post(tools::create_schedule),
                    )
                    .route("/api/tools/schedules/tick", post(tools::tick_schedules))
                    .route(
                        "/api/tools/schedules/{id}",
                        put(tools::update_schedule).delete(tools::delete_schedule),
                    )
                    .route(
                        "/api/tools/grants/{grant_id}",
                        axum::routing::delete(tools::revoke_grant),
                    )
                    .route(
                        "/api/tools/{id}/grants",
                        get(tools::list_grants).post(tools::create_grant),
                    )
                    .route("/api/tools/{id}/runs", get(tools::list_runs))
                    .route("/api/tools/{id}/audit", get(tools::list_audit))
                    .route(
                        "/api/tools/{id}",
                        get(tools::get).put(tools::update).delete(tools::delete),
                    )
                    .route("/api/tools/{id}/run", post(tools::run))
                    .route("/api/tools/{id}/test", post(tools::test_run))
                    .layer(axum::extract::DefaultBodyLimit::max(tools::BODY_LIMIT)),
            )
            .route("/api/media/{name}", get(media::get_media))
            .nest(
                "/api/agent",
                agent::router().layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    crate::api::run::rate_limit_agent_chat,
                )),
            )
            .nest("/api", goals::router())
            .nest("/api", objectives::router())
            .nest("/api", sales::router())
            .nest("/api", ledger::router())
            .nest("/api", execution_center::router())
            .nest("/api", analytics::router())
            .nest("/api", journal::router())
            .nest("/api", projecthub::router())
            .nest("/api", alertwim::router())
            .nest("/api", notes::router())
            .nest("/api", outreach::router(state.clone())),
    );

    // WebSocket routes authenticate inside their handlers (query token or
    // subprotocol), before the upgrade completes.
    let websockets = Router::new()
        .route("/ws", get(websockets::ws_handler))
        .route("/ws/telegram", get(websockets::telegram_ws_handler))
        .route("/ws/goals", get(websockets::goals_ws_handler))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            websockets::ws_auth_middleware,
        ));

    public
        .merge(protected)
        .merge(websockets)
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// CORS: same-origin and localhost dev servers only. Extra origins can be
/// allowed explicitly via `BOARDDO_CORS_ORIGINS` (comma-separated).
fn cors_layer(state: &SharedState) -> CorsLayer {
    let mut origins: Vec<String> = Vec::new();
    if let Ok(extra) = std::env::var("BOARDDO_CORS_ORIGINS") {
        for o in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            origins.push(o.to_string());
        }
    }
    let _ = state;
    let layer = CorsLayer::new().allow_methods(Any).allow_headers(Any);
    if origins.is_empty() {
        layer.allow_origin(AllowOrigin::list([
            "http://localhost:5173".parse().unwrap(),
            "http://127.0.0.1:5173".parse().unwrap(),
            "http://localhost:4173".parse().unwrap(),
            "http://127.0.0.1:4173".parse().unwrap(),
        ]))
    } else {
        let parsed: Vec<_> = origins.iter().filter_map(|o| o.parse().ok()).collect();
        layer.allow_origin(AllowOrigin::list(parsed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    async fn state_with_token() -> SharedState {
        let dir = std::env::temp_dir().join(format!("boarddo-api-{}", uuid::Uuid::now_v7()));
        let _ = std::fs::create_dir_all(&dir);
        let storage = crate::storage::Storage::connect("sqlite::memory:")
            .await
            .expect("storage");
        storage.migrate().await.expect("migrate");
        let secrets: std::sync::Arc<dyn crate::secrets::SecretStore> = std::sync::Arc::new(
            crate::secrets::EncryptedSqliteSecretStore::new(storage.pool().clone(), [9u8; 32]),
        );
        let connections = std::sync::Arc::new(crate::connections::StorageConnectionProvider::new(
            storage.clone(),
            secrets.clone(),
        ));
        let store = std::sync::Arc::new(boarddo_telegram::TelegramSessionStore::new(
            storage.pool().clone(),
        ));
        store.migrate().await.expect("telegram migrate");
        let (telegram, _) = boarddo_telegram::TelegramEngine::with_mock(store, dir.clone());
        let mut st = crate::state::AppState::new(
            storage,
            secrets,
            connections,
            std::sync::Arc::new(telegram),
            dir.clone(),
        );
        st.auth = crate::auth::ApiAuth::empty()
            .with_token("user", "owner-token-0123456789abcdef")
            .unwrap();
        std::sync::Arc::new(st)
    }

    async fn call(app: Router, req: Request<Body>) -> StatusCode {
        app.oneshot(req).await.unwrap().status()
    }

    fn req(method: &str, uri: &str, token: Option<&str>) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        b.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn health_is_public() {
        let app = router(state_with_token().await);
        assert_eq!(
            call(app, req("GET", "/api/health", None)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn protected_routes_reject_missing_or_wrong_token() {
        for uri in [
            "/api/workflows",
            "/api/executions",
            "/api/connections",
            "/api/agent/settings",
            "/api/goals",
            "/api/notes/topics",
            "/api/outreach/campaigns",
            "/api/telegram/accounts",
            "/api/runtimes",
            "/api/browser/status",
            "/api/extensions/projecthub",
            "/api/ledger",
            "/api/analytics/overview",
            "/api/deals",
            "/api/objectives",
            "/api/execution-center/feed",
            "/api/tool-journal",
        ] {
            let app = router(state_with_token().await);
            assert_eq!(
                call(app, req("GET", uri, None)).await,
                StatusCode::UNAUTHORIZED,
                "{uri} must require auth"
            );
            let app = router(state_with_token().await);
            assert_eq!(
                call(app, req("GET", uri, Some("wrong-token-0123456789abcdef"))).await,
                StatusCode::UNAUTHORIZED,
                "{uri} must reject a wrong token"
            );
        }
    }

    #[tokio::test]
    async fn protected_route_accepts_valid_token() {
        let app = router(state_with_token().await);
        let status = call(
            app,
            req(
                "GET",
                "/api/workflows",
                Some("owner-token-0123456789abcdef"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn websocket_upgrade_requires_token() {
        let app = router(state_with_token().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ws")
                    .header("connection", "upgrade")
                    .header("upgrade", "websocket")
                    .header("sec-websocket-version", "13")
                    .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // A bad token is rejected before the upgrade as well.
        let app = router(state_with_token().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ws?token=wrong-token-0123456789abcdef")
                    .header("connection", "upgrade")
                    .header("upgrade", "websocket")
                    .header("sec-websocket-version", "13")
                    .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // The valid token reaches the upgrade path (101 Switching Protocols).
        let app = router(state_with_token().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ws?token=owner-token-0123456789abcdef")
                    .header("connection", "upgrade")
                    .header("upgrade", "websocket")
                    .header("sec-websocket-version", "13")
                    .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Past the auth guard the request reaches axum's WebSocketUpgrade
        // extractor (which in this synthetic request reports 426, not 401).
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
    }

    #[tokio::test]
    async fn run_endpoint_is_rate_limited_per_caller() {
        let state = state_with_token().await;
        // Tighten the limiter so the test is deterministic.
        let app = router(state.clone());
        let token = "owner-token-0123456789abcdef";
        let mut last = StatusCode::OK;
        let mut limited = false;
        for _ in 0..21 {
            let mut r = Request::builder()
                .method("POST")
                .uri("/api/workflows/00000000-0000-0000-0000-000000000000/run")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            r.extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            last = call(app.clone(), r).await;
            if last == StatusCode::TOO_MANY_REQUESTS {
                limited = true;
                break;
            }
        }
        assert!(limited, "21st manual run must be rate limited, last={last}");
    }
}
