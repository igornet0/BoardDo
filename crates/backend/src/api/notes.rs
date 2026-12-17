//! Notes API — topics holding text, table and task blocks, written by the
//! user or by the AI agent (`author`).

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::state::SharedState;
use crate::storage::{NoteBlock, NoteTopic};

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;
type ApiError = (StatusCode, String);

const KINDS: &[&str] = &["text", "table", "task"];
const STATUSES: &[&str] = &["todo", "in_progress", "done", "blocked"];
const AUTHORS: &[&str] = &["user", "agent"];

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/notes/topics", get(list).post(create))
        .route(
            "/notes/topics/{id}",
            get(get_one).put(rename).delete(remove),
        )
        .route("/notes/topics/{id}/blocks", post(add_block))
        .route("/notes/blocks/{id}", put(update_block).delete(remove_block))
}

fn internal(e: anyhow::Error) -> ApiError {
    tracing::error!(error = %e, "internal error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal server error".to_string(),
    )
}

fn bad(msg: impl Into<String>) -> ApiError {
    (StatusCode::BAD_REQUEST, msg.into())
}

fn author_or_default(a: Option<String>) -> Result<String, ApiError> {
    let a = a.unwrap_or_else(|| "user".into());
    if AUTHORS.contains(&a.as_str()) {
        Ok(a)
    } else {
        Err(bad(format!("author must be one of {AUTHORS:?}")))
    }
}

fn check_status(s: &Option<String>) -> Result<(), ApiError> {
    match s {
        Some(s) if !STATUSES.contains(&s.as_str()) => {
            Err(bad(format!("status must be one of {STATUSES:?}")))
        }
        _ => Ok(()),
    }
}

/// Shape check per kind so the UI can always render what is stored.
fn check_content(kind: &str, c: &serde_json::Value) -> Result<(), ApiError> {
    let ok = match kind {
        "text" => c.get("text").is_some_and(|v| v.is_string()),
        "task" => c.get("title").is_some_and(|v| v.is_string()),
        "table" => {
            c.get("columns").is_some_and(|v| v.is_array())
                && c.get("rows")
                    .and_then(|v| v.as_array())
                    .is_some_and(|rows| rows.iter().all(|r| r.is_array()))
        }
        _ => return Err(bad(format!("kind must be one of {KINDS:?}"))),
    };
    if ok {
        Ok(())
    } else {
        Err(bad(format!("invalid content for kind `{kind}`")))
    }
}

#[derive(Deserialize)]
struct ListQuery {
    author: Option<String>,
}

#[derive(Deserialize)]
struct NewBlock {
    kind: String,
    content: serde_json::Value,
    status: Option<String>,
    author: Option<String>,
}

#[derive(Deserialize)]
struct CreateTopic {
    title: String,
    author: Option<String>,
    #[serde(default)]
    blocks: Vec<NewBlock>,
}

#[derive(Deserialize)]
struct RenameTopic {
    title: String,
}

#[derive(Deserialize)]
struct UpdateBlock {
    content: Option<serde_json::Value>,
    status: Option<String>,
    position: Option<i64>,
}

#[derive(Serialize)]
struct TopicWithBlocks {
    topic: NoteTopic,
    blocks: Vec<NoteBlock>,
}

async fn list(
    State(state): State<SharedState>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Vec<NoteTopic>> {
    state
        .storage
        .list_note_topics(q.author.as_deref())
        .await
        .map(Json)
        .map_err(internal)
}

async fn load_full(state: &SharedState, id: Uuid) -> Result<TopicWithBlocks, ApiError> {
    let topic = state
        .storage
        .get_note_topic(id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "topic not found".into()))?;
    let blocks = state.storage.list_note_blocks(id).await.map_err(internal)?;
    Ok(TopicWithBlocks { topic, blocks })
}

async fn insert_block(
    state: &SharedState,
    topic_id: Uuid,
    nb: NewBlock,
) -> Result<NoteBlock, ApiError> {
    check_content(&nb.kind, &nb.content)?;
    check_status(&nb.status)?;
    let status = match nb.kind.as_str() {
        "task" => Some(nb.status.unwrap_or_else(|| "todo".into())),
        _ => None,
    };
    let now = Utc::now();
    let b = NoteBlock {
        id: Uuid::now_v7(),
        topic_id,
        kind: nb.kind,
        content: nb.content,
        status,
        author: author_or_default(nb.author)?,
        position: state
            .storage
            .next_note_block_position(topic_id)
            .await
            .map_err(internal)?,
        created_at: now,
        updated_at: now,
    };
    state.storage.save_note_block(&b).await.map_err(internal)?;
    Ok(b)
}

async fn create(
    State(state): State<SharedState>,
    Json(req): Json<CreateTopic>,
) -> Result<(StatusCode, Json<TopicWithBlocks>), ApiError> {
    let title = req.title.trim();
    if title.is_empty() {
        return Err(bad("title is required"));
    }
    let author = author_or_default(req.author)?;
    // Validate every block before writing anything.
    for nb in &req.blocks {
        check_content(&nb.kind, &nb.content)?;
        check_status(&nb.status)?;
    }
    let now = Utc::now();
    let topic = NoteTopic {
        id: Uuid::now_v7(),
        title: title.to_string(),
        author: author.clone(),
        created_at: now,
        updated_at: now,
        block_count: 0,
    };
    state
        .storage
        .save_note_topic(&topic)
        .await
        .map_err(internal)?;
    for mut nb in req.blocks {
        nb.author = Some(nb.author.unwrap_or_else(|| author.clone()));
        insert_block(&state, topic.id, nb).await?;
    }
    Ok((
        StatusCode::CREATED,
        Json(load_full(&state, topic.id).await?),
    ))
}

async fn get_one(
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> ApiResult<TopicWithBlocks> {
    load_full(&state, id).await.map(Json)
}

async fn rename(
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(req): Json<RenameTopic>,
) -> ApiResult<TopicWithBlocks> {
    let title = req.title.trim();
    if title.is_empty() {
        return Err(bad("title is required"));
    }
    let mut full = load_full(&state, id).await?;
    full.topic.title = title.to_string();
    full.topic.updated_at = Utc::now();
    state
        .storage
        .save_note_topic(&full.topic)
        .await
        .map_err(internal)?;
    Ok(Json(full))
}

async fn remove(
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    match state
        .storage
        .delete_note_topic(id)
        .await
        .map_err(internal)?
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err((StatusCode::NOT_FOUND, "topic not found".into())),
    }
}

async fn add_block(
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(req): Json<NewBlock>,
) -> Result<(StatusCode, Json<NoteBlock>), ApiError> {
    load_full(&state, id).await?;
    let b = insert_block(&state, id, req).await?;
    Ok((StatusCode::CREATED, Json(b)))
}

async fn update_block(
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateBlock>,
) -> ApiResult<NoteBlock> {
    let mut b = state
        .storage
        .get_note_block(id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "block not found".into()))?;
    if let Some(c) = req.content {
        check_content(&b.kind, &c)?;
        b.content = c;
    }
    if req.status.is_some() {
        if b.kind != "task" {
            return Err(bad("status applies only to task blocks"));
        }
        check_status(&req.status)?;
        b.status = req.status;
    }
    if let Some(p) = req.position {
        b.position = p;
    }
    b.updated_at = Utc::now();
    state.storage.save_note_block(&b).await.map_err(internal)?;
    Ok(Json(b))
}

async fn remove_block(
    State(state): State<SharedState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    match state
        .storage
        .delete_note_block(id)
        .await
        .map_err(internal)?
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err((StatusCode::NOT_FOUND, "block not found".into())),
    }
}
