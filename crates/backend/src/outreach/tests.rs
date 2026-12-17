//! Outreach tests. The Telegram Bot API is always a local axum mock bound to
//! 127.0.0.1:0 and passed in through the connection's `api_base`; nothing
//! here talks to the real Telegram.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use boarddo_shared::v2::outreach::{ConsentStatus, DraftStatus, OutreachStage};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::objectives::tests::{
    AGENT_TEST_TOKEN, OWNER_TEST_TOKEN, authed_client, call, serve_api, test_state,
};
use crate::outreach::bot_api::{BotApi, redact_token};
use crate::outreach::{campaigns, drafts, inbound, leads, service, tools};
use crate::state::SharedState;
use boarddo_shared::v2::{AGENT_PRINCIPAL, OWNER_PRINCIPAL};

const BOT_TOKEN: &str = "123456:ABCDEFGHsecrethash";
const WEBHOOK_SECRET: &str = "s3cr3t";

// ---------------------------------------------------------------- mock ----

#[derive(Default)]
struct Mock {
    /// Scripted responses per Bot API method, consumed front to back.
    queue: HashMap<String, VecDeque<(u16, Value)>>,
    /// Every call seen: (method, body).
    seen: Vec<(String, Value)>,
    next_id: i64,
}

type MockRef = Arc<Mutex<Mock>>;

async fn mock_handler(
    State(m): State<MockRef>,
    Path((tok, method)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> (StatusCode, Json<Value>) {
    let body = body.map(|Json(b)| b).unwrap_or(Value::Null);
    let mut g = m.lock().unwrap();
    // The path must carry the configured token, otherwise Telegram answers 404.
    if tok != format!("bot{BOT_TOKEN}") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error_code": 404, "description": "Not Found"})),
        );
    }
    g.seen.push((method.clone(), body.clone()));
    if let Some((code, v)) = g.queue.get_mut(&method).and_then(|q| q.pop_front()) {
        return (StatusCode::from_u16(code).unwrap(), Json(v));
    }
    let v = match method.as_str() {
        "sendMessage" => {
            g.next_id += 1;
            json!({"ok": true, "result": {"message_id": 1000 + g.next_id, "date": 1_700_000_000, "chat": {"id": body.get("chat_id").cloned().unwrap_or(Value::Null)}}})
        }
        "getUpdates" => json!({"ok": true, "result": []}),
        _ => json!({"ok": true, "result": true}),
    };
    (StatusCode::OK, Json(v))
}

async fn mock_telegram() -> (String, MockRef) {
    let m: MockRef = Arc::new(Mutex::new(Mock::default()));
    let app = Router::new()
        .route("/{tok}/{method}", post(mock_handler))
        .with_state(m.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), m)
}

fn script(m: &MockRef, method: &str, code: u16, v: Value) {
    m.lock()
        .unwrap()
        .queue
        .entry(method.into())
        .or_default()
        .push_back((code, v));
}

fn sent(m: &MockRef, method: &str) -> Vec<Value> {
    m.lock()
        .unwrap()
        .seen
        .iter()
        .filter(|(k, _)| k == method)
        .map(|(_, b)| b.clone())
        .collect()
}

// ------------------------------------------------------------ fixtures ----

struct Fx {
    state: SharedState,
    mock: MockRef,
    conn: Uuid,
    cid: Uuid,
}

async fn connection(state: &SharedState, base: &str, webhook: bool) -> Uuid {
    let mut config = json!({"api_base": base});
    if webhook {
        config["webhook"] = json!(true);
    }
    state
        .connections
        .create(boarddo_shared::connection::CreateConnectionRequest {
            name: "outreach-bot".into(),
            connection_type: "telegram".into(),
            config,
            secret: Some(json!({"bot_token": BOT_TOKEN, "webhook_secret": WEBHOOK_SECRET})),
            enabled: true,
        })
        .await
        .unwrap()
        .id
}

async fn setup_with(webhook: bool) -> Fx {
    let state = test_state().await;
    let (base, mock) = mock_telegram().await;
    let conn = connection(&state, &base, webhook).await;
    let c = campaigns::create_campaign(
        &state,
        serde_json::from_value(json!({
            "name": "SaaS pilot",
            "product": "Invoice automation SaaS for small accounting firms",
            "audience": "owners of small accounting firms",
            "criteria": "бухгалтер; автоматизация; желательно excel; не вакансия; здоровье",
            "connection_id": conn,
            "bot_username": "boarddo_test_bot",
        }))
        .unwrap(),
        OWNER_PRINCIPAL,
    )
    .await
    .unwrap();
    Fx {
        state,
        mock,
        conn,
        cid: c.id,
    }
}

async fn setup() -> Fx {
    setup_with(false).await
}

async fn lead(fx: &Fx, username: &str, user_id: i64) -> boarddo_shared::v2::outreach::OutreachLead {
    let v = leads::upsert_lead(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!({
            "display_name": username,
            "username": username,
            "telegram_user_id": user_id,
            "source_link": format!("https://t.me/{username}"),
        }))
        .unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    serde_json::from_value(v["lead"].clone()).unwrap()
}

static UPDATE_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(5000);

fn private_msg(user_id: i64, username: &str, text: &str) -> Value {
    let uid = UPDATE_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    json!({
        "update_id": uid,
        "message": {
            "message_id": uid,
            "date": 1_700_000_000,
            "from": {"id": user_id, "is_bot": false, "username": username, "first_name": username},
            "chat": {"id": user_id, "type": "private"},
            "text": text,
        }
    })
}

/// The lead presses the campaign deep link: `/start l_<id>`.
async fn start_dm(fx: &Fx, l: &boarddo_shared::v2::outreach::OutreachLead) -> Value {
    let uid = l.telegram_user_id.unwrap();
    let name = l.username.clone().unwrap();
    inbound::process_update(
        &fx.state,
        fx.conn,
        &private_msg(uid, &name, &format!("/start l_{}", l.id.simple())),
    )
    .await
    .unwrap()
}

async fn dm_draft(fx: &Fx, lead_id: Uuid, text: &str) -> Result<Value, service::OutreachError> {
    drafts::create_draft(
        &fx.state,
        serde_json::from_value(
            json!({"campaign_id": fx.cid, "channel": "bot_dm", "text": text, "lead_id": lead_id}),
        )
        .unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
}

fn draft_id(v: &Value) -> Uuid {
    serde_json::from_value(v["draft"]["id"].clone()).unwrap()
}

async fn approved_dm(fx: &Fx, lead_id: Uuid) -> Uuid {
    let d = draft_id(
        &dm_draft(fx, lead_id, "Здравствуйте! Вот обещанная ссылка на демо.")
            .await
            .unwrap(),
    );
    drafts::approve_draft(&fx.state, d, None, OWNER_PRINCIPAL)
        .await
        .unwrap();
    d
}

async fn get_lead(fx: &Fx, id: Uuid) -> boarddo_shared::v2::outreach::OutreachLead {
    fx.state
        .storage
        .get_outreach_lead(id)
        .await
        .unwrap()
        .unwrap()
}

// ------------------------------------------------------------- DM gate ----

#[tokio::test]
async fn dm_without_consent_is_blocked_with_alternatives() {
    let fx = setup().await;
    let l = lead(&fx, "anna_acc", 111).await;
    let err = dm_draft(&fx, l.id, "Привет!").await.unwrap_err();
    // Why: a bot cannot DM a user who never started it; we must not pretend otherwise.
    assert_eq!(err.code, "consent_required");
    let alts = err.details.as_ref().unwrap()["alternatives"]
        .as_array()
        .unwrap()
        .clone();
    let kinds: Vec<&str> = alts.iter().map(|a| a["kind"].as_str().unwrap()).collect();
    // Group replies are only offered where the bot is a member and promotion is allowed.
    assert_eq!(kinds, vec!["deep_link", "inbound"]);
    let link = alts.iter().find(|a| a["kind"] == "deep_link").unwrap()["link"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        link,
        format!("https://t.me/boarddo_test_bot?start=l_{}", l.id.simple())
    );
    assert!(sent(&fx.mock, "sendMessage").is_empty());
}

#[tokio::test]
async fn agent_cannot_approve_and_unapproved_send_fails() {
    let fx = setup().await;
    let l = lead(&fx, "boris_acc", 222).await;
    start_dm(&fx, &l).await;
    let v = dm_draft(&fx, l.id, "Спасибо, что написали!").await.unwrap();
    assert_eq!(v["requires_approval"], json!(true));
    let d = draft_id(&v);
    let err = drafts::approve_draft(&fx.state, d, None, AGENT_PRINCIPAL)
        .await
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = drafts::send_draft(&fx.state, d, AGENT_PRINCIPAL)
        .await
        .unwrap_err();
    assert_eq!(err.code, "not_approved");
    assert!(sent(&fx.mock, "sendMessage").is_empty());
}

#[tokio::test]
async fn draft_idempotency_replays() {
    let fx = setup().await;
    let l = lead(&fx, "vera_acc", 333).await;
    start_dm(&fx, &l).await;
    let input = json!({"campaign_id": fx.cid, "channel": "bot_dm", "text": "Привет", "lead_id": l.id, "idempotency_key": "k-1"});
    let a = drafts::create_draft(
        &fx.state,
        serde_json::from_value(input.clone()).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    let b = drafts::create_draft(
        &fx.state,
        serde_json::from_value(input).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    assert_eq!(a["replayed"], json!(false));
    assert_eq!(b["replayed"], json!(true));
    assert_eq!(draft_id(&a), draft_id(&b));
    // A second, different pending DM for the same lead is refused.
    let err = dm_draft(&fx, l.id, "Другой текст").await.unwrap_err();
    assert_eq!(err.code, "duplicate_draft");
    // Sending twice replays, never double-sends.
    let d = draft_id(&a);
    drafts::approve_draft(&fx.state, d, None, OWNER_PRINCIPAL)
        .await
        .unwrap();
    let s1 = drafts::send_draft(&fx.state, d, OWNER_PRINCIPAL)
        .await
        .unwrap();
    let s2 = drafts::send_draft(&fx.state, d, OWNER_PRINCIPAL)
        .await
        .unwrap();
    assert!(!s1.replayed && s2.replayed);
    assert_eq!(sent(&fx.mock, "sendMessage").len(), 1);
}

// -------------------------------------------------- limits and errors ----

#[tokio::test]
async fn update_dedupe() {
    let fx = setup().await;
    let u = private_msg(444, "gleb_acc", "привет");
    let a = inbound::process_update(&fx.state, fx.conn, &u)
        .await
        .unwrap();
    let b = inbound::process_update(&fx.state, fx.conn, &u)
        .await
        .unwrap();
    assert_ne!(a["status"], json!("duplicate"));
    assert_eq!(b["status"], json!("duplicate"));
}

#[tokio::test]
async fn daily_cap_and_group_rate() {
    use crate::storage::SendReservation;
    use boarddo_shared::v2::outreach::SendChannel;
    let fx = setup().await;
    let now = chrono::Utc::now();
    for i in 0..20 {
        let r = fx
            .state
            .storage
            .reserve_outreach_message(
                Uuid::new_v4(),
                Uuid::new_v4(),
                fx.conn,
                fx.cid,
                None,
                SendChannel::GroupReply,
                &format!("@chat{i}"),
                now,
            )
            .await
            .unwrap();
        assert!(matches!(r, SendReservation::Reserved), "send {i}");
    }
    let r = fx
        .state
        .storage
        .reserve_outreach_message(
            Uuid::new_v4(),
            Uuid::new_v4(),
            fx.conn,
            fx.cid,
            None,
            SendChannel::GroupReply,
            "@other",
            now,
        )
        .await
        .unwrap();
    assert!(matches!(r, SendReservation::DailyCapReached));

    // Group rate is per chat per minute, on a fresh connection.
    let conn2 = connection(&fx.state, "http://127.0.0.1:9", false).await;
    for i in 0..20 {
        let r = fx
            .state
            .storage
            .reserve_outreach_message(
                Uuid::new_v4(),
                Uuid::new_v4(),
                conn2,
                fx.cid,
                None,
                SendChannel::GroupReply,
                "@busy",
                now,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                r,
                SendReservation::Reserved | SendReservation::DailyCapReached
            ),
            "{i}"
        );
    }
    let r = fx
        .state
        .storage
        .reserve_outreach_message(
            Uuid::new_v4(),
            Uuid::new_v4(),
            conn2,
            fx.cid,
            None,
            SendChannel::GroupReply,
            "@busy",
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        r,
        SendReservation::GroupRateReached | SendReservation::DailyCapReached
    ));
    // Same draft id twice → AlreadyReserved.
    let conn3 = connection(&fx.state, "http://127.0.0.1:9", false).await;
    let draft = Uuid::new_v4();
    let a = fx
        .state
        .storage
        .reserve_outreach_message(
            Uuid::new_v4(),
            draft,
            conn3,
            fx.cid,
            None,
            SendChannel::BotDm,
            "1",
            now,
        )
        .await
        .unwrap();
    let b = fx
        .state
        .storage
        .reserve_outreach_message(
            Uuid::new_v4(),
            draft,
            conn3,
            fx.cid,
            None,
            SendChannel::BotDm,
            "1",
            now,
        )
        .await
        .unwrap();
    assert!(matches!(a, SendReservation::Reserved));
    assert!(matches!(b, SendReservation::AlreadyReserved));
}

#[tokio::test]
async fn forbidden_403_marks_bot_blocked() {
    let fx = setup().await;
    let l = lead(&fx, "dina_acc", 555).await;
    start_dm(&fx, &l).await;
    let d = approved_dm(&fx, l.id).await;
    script(
        &fx.mock,
        "sendMessage",
        403,
        json!({"ok": false, "error_code": 403, "description": format!("Forbidden: bot was blocked by the user ({BOT_TOKEN})")}),
    );
    let err = drafts::send_draft(&fx.state, d, OWNER_PRINCIPAL)
        .await
        .unwrap_err();
    assert_eq!(err.code, "send_failed");
    assert!(
        !format!("{err:?}").contains(BOT_TOKEN),
        "token leaked: {err:?}"
    );
    let l2 = get_lead(&fx, l.id).await;
    assert!(l2.restrictions.iter().any(|r| r == "bot_blocked"));
    let draft = fx
        .state
        .storage
        .get_outreach_draft(d)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.status, DraftStatus::Failed);
    let errs = fx
        .state
        .storage
        .list_outreach_errors(fx.cid, 10)
        .await
        .unwrap();
    assert!(errs.iter().any(|e| e.kind == "forbidden"));
    assert!(errs.iter().all(|e| !e.message.contains(BOT_TOKEN)));
    // Further DMs are now refused by the gate.
    let err = dm_draft(&fx, l.id, "ещё раз").await.unwrap_err();
    assert_eq!(err.code, "bot_blocked");
}

#[tokio::test]
async fn rate_limit_429_and_server_5xx() {
    let fx = setup().await;
    let l = lead(&fx, "egor_acc", 666).await;
    start_dm(&fx, &l).await;
    let d = approved_dm(&fx, l.id).await;
    script(
        &fx.mock,
        "sendMessage",
        429,
        json!({"ok": false, "error_code": 429, "description": "Too Many Requests: retry after 60", "parameters": {"retry_after": 60}}),
    );
    let err = drafts::send_draft(&fx.state, d, OWNER_PRINCIPAL)
        .await
        .unwrap_err();
    assert_eq!(err.code, "retry_later");
    assert_eq!(err.details.as_ref().unwrap()["retry_after"], json!(60));
    assert_eq!(
        fx.state
            .storage
            .get_outreach_draft(d)
            .await
            .unwrap()
            .unwrap()
            .status,
        DraftStatus::Approved
    );

    for _ in 0..3 {
        script(
            &fx.mock,
            "sendMessage",
            502,
            json!({"ok": false, "error_code": 502, "description": "Bad Gateway"}),
        );
    }
    let err = drafts::send_draft(&fx.state, d, OWNER_PRINCIPAL)
        .await
        .unwrap_err();
    assert_eq!(err.code, "send_uncertain");
    assert_eq!(
        fx.state
            .storage
            .get_outreach_draft(d)
            .await
            .unwrap()
            .unwrap()
            .status,
        DraftStatus::Failed
    );
    assert_eq!(
        sent(&fx.mock, "sendMessage").len(),
        4,
        "1 rate-limited + 3 attempts"
    );
}

// ------------------------------------------------------------- consent ----

#[tokio::test]
async fn start_deep_link_gives_inbound_consent() {
    let fx = setup().await;
    let l = lead(&fx, "zoya_acc", 777).await;
    let v = start_dm(&fx, &l).await;
    assert_eq!(v["status"], json!("started"));
    assert_eq!(v["lead_id"], json!(l.id));
    let l2 = get_lead(&fx, l.id).await;
    assert_eq!(l2.consent, ConsentStatus::Inbound);
    assert_eq!(l2.contact_chat_id, Some(777));
    assert_eq!(l2.stage, OutreachStage::Replied);
}

#[tokio::test]
async fn stop_word_opts_out_and_suppresses() {
    let fx = setup().await;
    let l = lead(&fx, "igor_acc", 888).await;
    start_dm(&fx, &l).await;
    inbound::process_update(&fx.state, fx.conn, &private_msg(888, "igor_acc", "стоп"))
        .await
        .unwrap();
    let l2 = get_lead(&fx, l.id).await;
    assert_eq!(l2.consent, ConsentStatus::OptedOut);
    let keys = crate::storage::suppression_key(Some(888), Some("igor_acc"));
    assert!(
        fx.state
            .storage
            .is_outreach_suppressed(&keys)
            .await
            .unwrap()
    );
    let err = dm_draft(&fx, l.id, "Ещё предложение").await.unwrap_err();
    assert!(
        ["opted_out", "do_not_contact", "lead_rejected"].contains(&err.code.as_str()),
        "{}",
        err.code
    );
    // A re-added lead with the same identity stays suppressed.
    let v = leads::upsert_lead(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!({"username": "igor_acc", "telegram_user_id": 888, "source_link": "https://t.me/igor_acc"})).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await;
    if let Ok(v) = v {
        let id: Uuid = serde_json::from_value(v["lead"]["id"].clone()).unwrap();
        assert!(dm_draft(&fx, id, "x").await.is_err());
    }
}

// ---------------------------------------------------------- leads/CRM ----

#[tokio::test]
async fn lead_dedupe_correction_and_deletion() {
    let fx = setup().await;
    let a = lead(&fx, "kira_acc", 999).await;
    // Same user id under a new username → same lead.
    let v = leads::upsert_lead(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!({"username": "kira_new", "telegram_user_id": 999, "source_link": "https://t.me/kira_new"})).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    assert_eq!(v["created"], json!(false));
    assert_eq!(v["lead"]["id"], json!(a.id));
    assert_eq!(
        fx.state
            .storage
            .list_outreach_leads(fx.cid, None)
            .await
            .unwrap()
            .len(),
        1
    );

    // Correction is owner only.
    let corr: leads::LeadCorrection =
        serde_json::from_value(json!({"display_name": "Кира", "add_restrictions": ["no_dm"]}))
            .unwrap();
    assert_eq!(
        leads::correct_lead(&fx.state, a.id, corr.clone(), AGENT_PRINCIPAL)
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    let l = leads::correct_lead(&fx.state, a.id, corr, OWNER_PRINCIPAL)
        .await
        .unwrap();
    assert_eq!(l.display_name, "Кира");
    assert!(l.restrictions.iter().any(|r| r == "no_dm"));
    let bad: leads::LeadCorrection =
        serde_json::from_value(json!({"consent": "opted_in"})).unwrap();
    assert_eq!(
        leads::correct_lead(&fx.state, a.id, bad, OWNER_PRINCIPAL)
            .await
            .unwrap_err()
            .code,
        "invalid_input"
    );

    assert_eq!(
        leads::delete_lead(&fx.state, a.id, true, AGENT_PRINCIPAL)
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    let d = leads::delete_lead(&fx.state, a.id, true, OWNER_PRINCIPAL)
        .await
        .unwrap();
    assert_eq!(d["deleted"], json!(true));
    assert!(
        fx.state
            .storage
            .get_outreach_lead(a.id)
            .await
            .unwrap()
            .is_none()
    );
    let keys = crate::storage::suppression_key(Some(999), Some("kira_new"));
    assert!(
        fx.state
            .storage
            .is_outreach_suppressed(&keys)
            .await
            .unwrap()
    );
}

async fn community(fx: &Fx, link: &str, kind: &str) -> Value {
    campaigns::discover_communities(
        &fx.state,
        fx.cid,
        serde_json::from_value(
            json!([{"link": link, "title": "Бухгалтеры", "kind": kind, "allows_promotion": true}]),
        )
        .unwrap(),
        // Why owner: only the owner may assert that a community allows promotion.
        OWNER_PRINCIPAL,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn qualification_ignores_sensitive_data() {
    let fx = setup().await;
    community(&fx, "https://t.me/buh_chat", "public_group").await;
    let v = campaigns::analyze_public_content(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!([
            {"source": "https://t.me/buh_chat/10", "text": "Я бухгалтер, ищу автоматизацию счетов, работаю в excel", "author_username": "lena_buh"},
            {"source": "https://t.me/buh_chat/11", "text": "Бухгалтер, проблемы со здоровьем и религия", "author_username": "lena_buh"}
        ]))
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(v.to_string().contains("sensitive_content"), "{v}");
    let posts = fx
        .state
        .storage
        .list_outreach_posts(fx.cid, None)
        .await
        .unwrap();
    assert!(
        posts
            .iter()
            .all(|p| !p.snippet.to_lowercase().contains("здоров"))
    );
    let l = lead(&fx, "lena_buh", 1234).await;
    let q = leads::qualify_lead(&fx.state, l.id, AGENT_PRINCIPAL)
        .await
        .unwrap();
    let r = &q["result"];
    assert_eq!(r["qualified"], json!(true), "{q}");
    let ev = r["evidence"].to_string().to_lowercase();
    assert!(!ev.contains("здоров") && !ev.contains("религ"), "{ev}");
    // The sensitive criterion "здоровье" was never used as a criterion.
    assert!(!r["matched_must"].to_string().contains("здоров"));
}

#[tokio::test]
async fn metrics_and_cac() {
    let fx = setup().await;
    campaigns::update_campaign(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!({"spend": 300.0})).unwrap(),
        OWNER_PRINCIPAL,
    )
    .await
    .unwrap();
    for (i, name) in ["metric_one", "metric_two", "metric_three"]
        .iter()
        .enumerate()
    {
        let l = lead(&fx, name, 2000 + i as i64).await;
        start_dm(&fx, &l).await;
        leads::update_lead_crm(
            &fx.state,
            serde_json::from_value(json!({"lead_id": l.id, "stage": "interested"})).unwrap(),
            AGENT_PRINCIPAL,
        )
        .await
        .unwrap();
        if i < 2 {
            let up =
                serde_json::from_value(json!({"lead_id": l.id, "stage": "converted"})).unwrap();
            assert_eq!(
                leads::update_lead_crm(
                    &fx.state,
                    serde_json::from_value(json!({"lead_id": l.id, "stage": "converted"})).unwrap(),
                    AGENT_PRINCIPAL
                )
                .await
                .unwrap_err()
                .code,
                "forbidden"
            );
            leads::update_lead_crm(&fx.state, up, OWNER_PRINCIPAL)
                .await
                .unwrap();
        }
    }
    let m = service::metrics(&fx.state, fx.cid).await.unwrap();
    assert_eq!(m["metrics"]["converted"], json!(2));
    // Why 0: `inbound` counts leads whose *source* is the bot (they found us);
    // these were found by research and later pressed Start on a lead link.
    assert_eq!(m["metrics"]["inbound"], json!(0));
    assert_eq!(m["metrics"]["found"], json!(3));
    assert_eq!(m["metrics"]["cac"], json!(150.0));
    assert_eq!(m["stages"]["converted"], json!(2));
    assert_eq!(m["stages"]["interested"], json!(1));
}

#[tokio::test]
async fn crm_rules_and_idempotency() {
    let fx = setup().await;
    let l = lead(&fx, "crm_acc", 3001).await;
    let e = leads::update_lead_crm(
        &fx.state,
        serde_json::from_value(json!({"lead_id": l.id, "stage": "contacted"})).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "system_stage");
    let up = json!({"lead_id": l.id, "note": "звонок назначен", "idempotency_key": "n1"});
    let a = leads::update_lead_crm(
        &fx.state,
        serde_json::from_value(up.clone()).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    let b = leads::update_lead_crm(
        &fx.state,
        serde_json::from_value(up).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    assert_eq!(a["replayed"], json!(false));
    assert_eq!(b["replayed"], json!(true));
    let e = leads::update_lead_crm(
        &fx.state,
        serde_json::from_value(json!({"lead_id": l.id})).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "invalid_input");
}

// ------------------------------------------------------------ security ----

#[test]
fn token_redaction() {
    let s = format!("POST https://api.telegram.org/bot{BOT_TOKEN}/sendMessage failed");
    let r = redact_token(&s, BOT_TOKEN);
    assert!(
        !r.contains(BOT_TOKEN) && !r.contains("ABCDEFGHsecrethash"),
        "{r}"
    );
    let api = BotApi::new("http://127.0.0.1:1", BOT_TOKEN);
    assert!(!api.redact(&s).contains(BOT_TOKEN));
    assert!(!format!("{api:?}").contains("secrethash"));
}

#[tokio::test]
async fn webhook_secret_is_checked() {
    let fx = setup_with(true).await;
    let api = serve_api(fx.state.clone()).await;
    let http = reqwest::Client::new();
    let url = format!("{api}/outreach/webhook/{}", fx.conn);
    let body = private_msg(4001, "web_acc", "привет");
    let r = http.post(&url).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 403, "missing secret");
    let r = http
        .post(&url)
        .header("x-telegram-bot-api-secret-token", "wrong")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "wrong secret");
    let r = http
        .post(format!("{api}/outreach/webhook/{}", Uuid::new_v4()))
        .header("x-telegram-bot-api-secret-token", WEBHOOK_SECRET)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "unknown connection");
    let r = http
        .post(&url)
        .header("x-telegram-bot-api-secret-token", WEBHOOK_SECRET)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    // Polling-mode connections reject webhooks.
    let polling = connection(&fx.state, "http://127.0.0.1:9", false).await;
    let r = http
        .post(format!("{api}/outreach/webhook/{polling}"))
        .header("x-telegram-bot-api-secret-token", WEBHOOK_SECRET)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
}

#[tokio::test]
async fn outreach_api_is_owner_only() {
    let fx = setup().await;
    let api = serve_api(fx.state.clone()).await;
    let agent = authed_client(AGENT_TEST_TOKEN);
    let owner = authed_client(OWNER_TEST_TOKEN);
    for url in [
        format!("{api}/outreach/campaigns"),
        format!("{api}/outreach/campaigns/{}/metrics", fx.cid),
    ] {
        let r = agent.get(&url).send().await.unwrap();
        assert_eq!(r.status(), 403, "{url}");
    }
    let r = agent
        .post(format!("{api}/outreach/campaigns"))
        .json(&json!({"name": "x", "product": "p", "audience": "a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let v = call(
        &owner,
        reqwest::Method::GET,
        format!("{api}/outreach/campaigns/{}/metrics", fx.cid),
        Value::Null,
    )
    .await;
    assert_eq!(v["campaign_id"], json!(fx.cid));
}

// ---------------------------------------------------- agent tools/API ----

#[tokio::test]
async fn tool_dispatch_and_registry() {
    use boarddo_shared::v2::tool_registry::{SideEffect, lookup_tool, missing_required_inputs};
    let fx = setup().await;
    for id in [
        "telegram.discover_communities",
        "telegram.analyze_public_content",
        "leads.create_or_update",
        "leads.qualify",
        "telegram.create_message_draft",
        "telegram.process_incoming",
        "crm.update_lead",
        "crm.get_outreach_metrics",
        "telegram.send_message",
    ] {
        let d = lookup_tool(id).unwrap_or_else(|| panic!("{id} missing from registry"));
        assert!(d.available, "{id}");
    }
    assert_eq!(
        lookup_tool("crm.get_outreach_metrics").unwrap().side_effect,
        SideEffect::None
    );
    assert_eq!(
        lookup_tool("telegram.send_message").unwrap().side_effect,
        SideEffect::External
    );
    let d = lookup_tool("telegram.create_message_draft").unwrap();
    let mut missing = missing_required_inputs(d, &json!({"campaign_id": fx.cid}));
    missing.sort();
    assert_eq!(missing, vec!["channel".to_string(), "text".to_string()]);

    // Schema: unknown fields and unknown tools are invalid input.
    let e = tools::execute(
        &fx.state,
        "crm.get_outreach_metrics",
        &json!({"campaign_id": fx.cid, "bogus": 1}),
    )
    .await
    .unwrap_err();
    assert!(e.starts_with("invalid_input"), "{e}");
    let e = tools::execute(&fx.state, "telegram.nope", &json!({}))
        .await
        .unwrap_err();
    assert!(e.contains("unknown outreach tool"), "{e}");
    let e = tools::execute(&fx.state, "leads.qualify", &json!({}))
        .await
        .unwrap_err();
    assert!(e.starts_with("invalid_input"), "{e}");
    // Permissions: the agent can not convert, and can not send unapproved drafts.
    let v = tools::execute(&fx.state, "leads.create_or_update", &json!({"campaign_id": fx.cid, "username": "tool_acc", "telegram_user_id": 5001, "source_link": "https://t.me/tool_acc"})).await.unwrap();
    let lid = v["lead"]["id"].clone();
    let e = tools::execute(
        &fx.state,
        "crm.update_lead",
        &json!({"lead_id": lid, "stage": "converted"}),
    )
    .await
    .unwrap_err();
    assert!(e.starts_with("forbidden"), "{e}");
    let m = tools::execute(
        &fx.state,
        "crm.get_outreach_metrics",
        &json!({"campaign_id": fx.cid}),
    )
    .await
    .unwrap();
    assert_eq!(m["metrics"]["found"], json!(1));
}

#[tokio::test]
async fn send_message_and_group_reply_through_tools() {
    let fx = setup().await;
    let l = lead(&fx, "send_acc", 6001).await;
    start_dm(&fx, &l).await;
    let v = tools::execute(&fx.state, "telegram.create_message_draft", &json!({"campaign_id": fx.cid, "channel": "bot_dm", "text": "Вот ссылка на демо", "lead_id": l.id})).await.unwrap();
    let d = draft_id(&v);
    let e = tools::execute(&fx.state, "telegram.send_message", &json!({"draft_id": d}))
        .await
        .unwrap_err();
    assert!(e.starts_with("not_approved"), "{e}");
    drafts::approve_draft(&fx.state, d, None, OWNER_PRINCIPAL)
        .await
        .unwrap();
    let s = tools::execute(&fx.state, "telegram.send_message", &json!({"draft_id": d}))
        .await
        .unwrap();
    assert_eq!(s["draft"]["status"], json!("sent"), "{s}");
    let msgs = sent(&fx.mock, "sendMessage");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["chat_id"], json!(6001));
    assert!(
        msgs[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Вот ссылка на демо")
    );
    let l2 = get_lead(&fx, l.id).await;
    assert_eq!(l2.messages_sent, 1);
    assert_eq!(l2.unanswered, 1);
    // One unanswered DM → no follow-up until the lead replies.
    assert_eq!(
        dm_draft(&fx, l.id, "Напоминаю").await.unwrap_err().code,
        "awaiting_reply"
    );

    // Group reply: the bot has to be a member; then it replies to the post.
    let c = community(&fx, "https://t.me/buh_group", "public_group").await;
    let comm_id: Uuid = serde_json::from_value(c["communities"][0]["id"].clone()).unwrap();
    let reply = json!({"campaign_id": fx.cid, "channel": "group_reply", "text": "Есть бесплатный шаблон", "community_id": comm_id, "reply_to_message_id": 42});
    let e = drafts::create_draft(
        &fx.state,
        serde_json::from_value(reply.clone()).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "bot_not_member");
    campaigns::update_community(
        &fx.state,
        comm_id,
        serde_json::from_value(json!({"bot_member": true})).unwrap(),
        OWNER_PRINCIPAL,
    )
    .await
    .unwrap();
    let g = draft_id(
        &drafts::create_draft(
            &fx.state,
            serde_json::from_value(reply).unwrap(),
            AGENT_PRINCIPAL,
        )
        .await
        .unwrap(),
    );
    drafts::approve_draft(&fx.state, g, None, OWNER_PRINCIPAL)
        .await
        .unwrap();
    drafts::send_draft(&fx.state, g, AGENT_PRINCIPAL)
        .await
        .unwrap();
    let msgs = sent(&fx.mock, "sendMessage");
    assert_eq!(msgs[1]["chat_id"], json!("@buh_group"));
    assert_eq!(
        msgs[1]["reply_parameters"]["message_id"]
            .as_i64()
            .or(msgs[1]["reply_to_message_id"].as_i64()),
        Some(42),
        "{}",
        msgs[1]
    );
}

#[tokio::test]
async fn get_updates_dedupe_retry_and_error_log() {
    let fx = setup().await;
    let l = lead(&fx, "poll_acc", 7001).await;
    let start = private_msg(7001, "poll_acc", &format!("/start l_{}", l.id.simple()));
    let reply = private_msg(7001, "poll_acc", "интересно, покажите демо");
    script(
        &fx.mock,
        "getUpdates",
        200,
        json!({"ok": true, "result": [start.clone(), reply.clone(), start]}),
    );
    let v = inbound::poll_connection(&fx.state, fx.conn).await.unwrap();
    assert_eq!(v["received"], json!(3));
    assert_eq!(v["statuses"]["duplicate"], json!(1), "{v}");
    assert_eq!(
        v["next_offset"],
        json!(reply["update_id"].as_i64().unwrap() + 1)
    );
    let l2 = get_lead(&fx, l.id).await;
    assert_eq!(l2.consent, ConsentStatus::Inbound);
    assert_eq!(l2.stage, OutreachStage::Interested);
    let calls = sent(&fx.mock, "getUpdates");
    assert!(calls.len() == 1);

    // Next poll uses the stored offset.
    inbound::poll_connection(&fx.state, fx.conn).await.unwrap();
    let calls = sent(&fx.mock, "getUpdates");
    assert_eq!(calls[1]["offset"], v["next_offset"]);

    // 5xx is retried, then succeeds.
    script(
        &fx.mock,
        "getUpdates",
        500,
        json!({"ok": false, "error_code": 500, "description": "Internal"}),
    );
    inbound::poll_connection(&fx.state, fx.conn).await.unwrap();
    assert_eq!(sent(&fx.mock, "getUpdates").len(), 4);

    // 401 is logged against the campaign (redacted) and surfaced.
    script(
        &fx.mock,
        "getUpdates",
        401,
        json!({"ok": false, "error_code": 401, "description": format!("Unauthorized {BOT_TOKEN}")}),
    );
    let e = inbound::poll_connection(&fx.state, fx.conn)
        .await
        .unwrap_err();
    assert_eq!(e.code, "telegram_error");
    assert!(!format!("{e:?}").contains(BOT_TOKEN));
    let errs = fx
        .state
        .storage
        .list_outreach_errors(fx.cid, 10)
        .await
        .unwrap();
    assert!(errs.iter().any(|e| e.kind == "unauthorized"), "{errs:?}");
    assert!(errs.iter().all(|e| !e.message.contains(BOT_TOKEN)));
}

#[tokio::test]
async fn provenance_is_recorded() {
    let fx = setup().await;
    let v = tools::execute(&fx.state, "telegram.discover_communities", &json!({"campaign_id": fx.cid, "communities": [{"link": "https://t.me/acc_news", "kind": "public_channel"}, {"link": "not a link"}]})).await.unwrap();
    assert_eq!(v["added"], json!(1));
    assert!(!v["rejected"].as_array().unwrap().is_empty());
    let comms = fx
        .state
        .storage
        .list_outreach_communities(fx.cid)
        .await
        .unwrap();
    assert_eq!(comms[0].source, format!("manual_link:{AGENT_PRINCIPAL}"));
    assert!(!comms[0].bot_member, "membership is never assumed");
    tools::execute(&fx.state, "telegram.analyze_public_content", &json!({"campaign_id": fx.cid, "posts": [{"source": "https://t.me/acc_news/5", "text": "Бухгалтер ищет автоматизацию", "author_username": "prov_acc"}]})).await.unwrap();
    // A post from an unregistered community is not accepted as evidence.
    let bad = tools::execute(&fx.state, "telegram.analyze_public_content", &json!({"campaign_id": fx.cid, "posts": [{"source": "https://t.me/elsewhere/1", "text": "бухгалтер", "author_username": "x"}]})).await;
    let bad = bad.unwrap();
    assert_eq!(bad["stored"], json!(0));
    assert_eq!(bad["skipped"].as_array().unwrap().len(), 1);
    let v = tools::execute(&fx.state, "leads.create_or_update", &json!({"campaign_id": fx.cid, "username": "prov_acc", "source": "public_post", "source_link": "https://t.me/acc_news/5"})).await.unwrap();
    assert_eq!(v["lead"]["source"], json!("public_post"));
    assert_eq!(v["lead"]["source_link"], json!("https://t.me/acc_news/5"));
    let lid: Uuid = serde_json::from_value(v["lead"]["id"].clone()).unwrap();
    let q = tools::execute(&fx.state, "leads.qualify", &json!({"lead_id": lid}))
        .await
        .unwrap();
    let ev = &q["result"]["evidence"];
    assert!(ev.to_string().contains("https://t.me/acc_news/5"), "{q}");
    let events = fx
        .state
        .storage
        .list_outreach_lead_events(lid)
        .await
        .unwrap();
    assert!(events.iter().any(|e| e.actor == AGENT_PRINCIPAL));
}

#[test]
fn allowlist_restricts_outreach_tools() {
    use boarddo_shared::v2::ToolScope;
    let scope = ToolScope::new().with(
        "goal:x",
        vec![
            "telegram.create_message_draft".into(),
            "crm.get_outreach_metrics".into(),
        ],
    );
    assert!(
        scope
            .check_node("telegram.create_message_draft", &json!({}))
            .is_ok()
    );
    assert!(
        scope
            .check_node("crm.get_outreach_metrics", &json!({}))
            .is_ok()
    );
    let e = scope
        .check_node("telegram.send_message", &json!({"draft_id": "x"}))
        .unwrap_err();
    assert!(e.contains("allowlist"), "{e}");
    assert!(
        scope
            .check_node("leads.create_or_update", &json!({}))
            .is_err()
    );
}

// ------------------------------------------------------------------ demo ----

/// End-to-end walkthrough of a lawful SaaS outreach campaign against a mocked
/// Bot API. Run with `cargo test -p smartdo demo_saas -- --nocapture`.
#[tokio::test]
async fn demo_saas_outreach_12_steps() {
    let fx = setup().await;

    println!("1. product + audience");
    let camp = service::campaign(&fx.state, fx.cid).await.unwrap();
    // Why: every later gate (relevance, deep links, sends) hangs off the campaign.
    assert!(camp.product.contains("Invoice automation"));
    assert_eq!(camp.bot_username.as_deref(), Some("boarddo_test_bot"));

    println!("2. communities (public links supplied by a human; the Bot API has no search)");
    let v = community(&fx, "https://t.me/buh_chat", "public_group").await;
    let group: Uuid = serde_json::from_value(v["communities"][0]["id"].clone()).unwrap();
    // Why: membership is never assumed — the bot must actually be added.
    assert_eq!(v["communities"][0]["bot_member"], json!(false));
    assert!(v["note"].as_str().unwrap().contains("no community search"));

    println!("3. relevance");
    let rel = v["communities"][0]["relevance"].as_f64().unwrap();
    println!("   buh_chat relevance = {rel}");
    // Why: the title matches a must-have criterion ("бухгалтер").
    assert!(rel > 0.0);

    println!("4. analysis of public posts");
    let a = campaigns::analyze_public_content(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!([
            {"source": "https://t.me/buh_chat/100", "text": "Я бухгалтер, ищу автоматизацию счетов в excel", "author_username": "olga_buh"},
            {"source": "https://t.me/buh_chat/101", "text": "Бухгалтер, у меня проблемы со здоровьем", "author_username": "olga_buh"}
        ]))
        .unwrap(),
    )
    .await
    .unwrap();
    // Why: sensitive content (health) is dropped, never stored or scored.
    assert_eq!(a["stored"], json!(1), "{a}");
    assert!(a.to_string().contains("sensitive_content"));

    println!("5. leads");
    let v = leads::upsert_lead(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!({"username": "olga_buh", "telegram_user_id": 9001, "source": "public_post", "source_link": "https://t.me/buh_chat/100"})).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    let lead_id: Uuid = serde_json::from_value(v["lead"]["id"].clone()).unwrap();
    // Why: provenance — every lead points at the public post it came from.
    assert_eq!(v["lead"]["source_link"], json!("https://t.me/buh_chat/100"));

    println!("6. scoring");
    let q = leads::qualify_lead(&fx.state, lead_id, AGENT_PRINCIPAL)
        .await
        .unwrap();
    println!(
        "   score = {}, qualified = {}",
        q["result"]["score"], q["result"]["qualified"]
    );
    // Why: the post matches must-haves (бухгалтер, автоматизация) and a nice-to-have (excel).
    assert_eq!(q["result"]["qualified"], json!(true), "{q}");

    println!("7. drafts — a cold DM is blocked, lawful alternatives are offered");
    let err = dm_draft(
        &fx,
        lead_id,
        "Здравствуйте! Покажу, как автоматизировать счета",
    )
    .await
    .unwrap_err();
    // Why: the bot cannot message someone who never started it.
    assert_eq!(err.code, "consent_required");
    let alts = err.details.unwrap()["alternatives"].clone();
    println!("   alternatives: {alts}");
    assert!(
        alts.to_string()
            .contains(&format!("start=l_{}", lead_id.simple()))
    );
    assert!(sent(&fx.mock, "sendMessage").is_empty());
    // The owner adds the bot to the group (which allows promotion); now a reply is possible.
    campaigns::update_community(
        &fx.state,
        group,
        serde_json::from_value(json!({"bot_member": true})).unwrap(),
        OWNER_PRINCIPAL,
    )
    .await
    .unwrap();
    let reply = drafts::create_draft(
        &fx.state,
        serde_json::from_value(json!({"campaign_id": fx.cid, "channel": "group_reply", "community_id": group, "reply_to_message_id": 100, "lead_id": lead_id,
            "text": "Есть бесплатный шаблон автоматизации счетов — напишите боту @boarddo_test_bot"})).unwrap(),
        AGENT_PRINCIPAL,
    )
    .await
    .unwrap();
    let reply_id = draft_id(&reply);

    println!("8. approval (human-in-the-loop)");
    // Why: the agent may draft but never approve its own outbound messages.
    assert_eq!(
        drafts::approve_draft(&fx.state, reply_id, None, AGENT_PRINCIPAL)
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    let d = drafts::approve_draft(&fx.state, reply_id, None, OWNER_PRINCIPAL)
        .await
        .unwrap();
    assert_eq!(d.status, DraftStatus::Approved);

    println!("9. permitted send: group reply, then a DM after /start");
    drafts::send_draft(&fx.state, reply_id, AGENT_PRINCIPAL)
        .await
        .unwrap();
    let msgs = sent(&fx.mock, "sendMessage");
    assert_eq!(msgs[0]["chat_id"], json!("@buh_chat"));
    // The person opens the deep link and presses Start → DM consent.
    let l = get_lead(&fx, lead_id).await;
    start_dm(&fx, &l).await;
    assert_eq!(get_lead(&fx, lead_id).await.consent, ConsentStatus::Inbound);
    let dm = approved_dm(&fx, lead_id).await;
    drafts::send_draft(&fx.state, dm, AGENT_PRINCIPAL)
        .await
        .unwrap();
    let msgs = sent(&fx.mock, "sendMessage");
    // Why: the DM goes to the private chat the user opened, not to a username.
    assert_eq!(msgs[1]["chat_id"], json!(9001));
    assert_eq!(msgs.len(), 2);

    println!("10. replies");
    inbound::process_update(
        &fx.state,
        fx.conn,
        &private_msg(9001, "olga_buh", "Интересно, сколько стоит?"),
    )
    .await
    .unwrap();
    let l = get_lead(&fx, lead_id).await;
    // Why: a reply clears the unanswered counter and moves the funnel forward.
    assert_eq!(l.unanswered, 0);
    assert_eq!(l.stage, OutreachStage::Interested);

    println!("11. CRM stages");
    // Why: only the owner can record revenue-bearing outcomes.
    let conv = json!({"lead_id": lead_id, "stage": "converted", "note": "оплатил тариф Pro"});
    assert_eq!(
        leads::update_lead_crm(
            &fx.state,
            serde_json::from_value(conv.clone()).unwrap(),
            AGENT_PRINCIPAL
        )
        .await
        .unwrap_err()
        .code,
        "forbidden"
    );
    leads::update_lead_crm(
        &fx.state,
        serde_json::from_value(conv).unwrap(),
        OWNER_PRINCIPAL,
    )
    .await
    .unwrap();
    campaigns::update_campaign(
        &fx.state,
        fx.cid,
        serde_json::from_value(json!({"spend": 120.0})).unwrap(),
        OWNER_PRINCIPAL,
    )
    .await
    .unwrap();

    println!("12. report");
    let m = service::metrics(&fx.state, fx.cid).await.unwrap();
    println!("   {}", m["metrics"]);
    // Why: the report is computed from real events only (sent messages, replies, stages).
    assert_eq!(m["metrics"]["communities"], json!(1));
    assert_eq!(m["metrics"]["found"], json!(1));
    assert_eq!(m["metrics"]["qualified"], json!(1));
    assert_eq!(m["metrics"]["contacted"], json!(1));
    assert_eq!(m["metrics"]["replies"], json!(1));
    assert_eq!(m["metrics"]["converted"], json!(1));
    assert_eq!(m["metrics"]["messages_sent"], json!(2));
    assert_eq!(m["metrics"]["cac"], json!(120.0));
}
