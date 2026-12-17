//! Notes persistence — topics with ordered blocks (text, table, task).
//! Both the user and the AI agent write here; `author` tells them apart.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use super::Storage;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteTopic {
    pub id: Uuid,
    pub title: String,
    pub author: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub block_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteBlock {
    pub id: Uuid,
    pub topic_id: Uuid,
    /// `text` | `table` | `task`
    pub kind: String,
    /// text: `{"text": ".."}`; table: `{"columns": [..], "rows": [[..]]}`;
    /// task: `{"title": ".."}`
    pub content: serde_json::Value,
    /// Only for tasks: `todo` | `in_progress` | `done` | `blocked`.
    pub status: Option<String>,
    pub author: String,
    pub position: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(FromRow)]
struct TopicRow {
    id: String,
    title: String,
    author: String,
    created_at: String,
    updated_at: String,
    block_count: i64,
}

#[derive(FromRow)]
struct BlockRow {
    id: String,
    topic_id: String,
    kind: String,
    content: String,
    status: Option<String>,
    author: String,
    position: i64,
    created_at: String,
    updated_at: String,
}

fn ts(s: &str) -> anyhow::Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
}

impl TopicRow {
    fn into_topic(self) -> anyhow::Result<NoteTopic> {
        Ok(NoteTopic {
            id: self.id.parse()?,
            title: self.title,
            author: self.author,
            created_at: ts(&self.created_at)?,
            updated_at: ts(&self.updated_at)?,
            block_count: self.block_count,
        })
    }
}

impl BlockRow {
    fn into_block(self) -> anyhow::Result<NoteBlock> {
        Ok(NoteBlock {
            id: self.id.parse()?,
            topic_id: self.topic_id.parse()?,
            kind: self.kind,
            content: serde_json::from_str(&self.content)?,
            status: self.status,
            author: self.author,
            position: self.position,
            created_at: ts(&self.created_at)?,
            updated_at: ts(&self.updated_at)?,
        })
    }
}

const TOPIC_SELECT: &str = "SELECT t.id, t.title, t.author, t.created_at, t.updated_at,
        (SELECT COUNT(*) FROM note_blocks b WHERE b.topic_id = t.id) AS block_count
     FROM note_topics t";

const BLOCK_SELECT: &str = "SELECT id, topic_id, kind, content, status, author, position,
        created_at, updated_at FROM note_blocks";

impl Storage {
    pub async fn migrate_notes(&self) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS note_topics (
                id TEXT PRIMARY KEY NOT NULL,
                title TEXT NOT NULL,
                author TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )
        .execute(self.pool())
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS note_blocks (
                id TEXT PRIMARY KEY NOT NULL,
                topic_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                content TEXT NOT NULL,
                status TEXT,
                author TEXT NOT NULL,
                position INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )
        .execute(self.pool())
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_note_blocks_topic ON note_blocks(topic_id, position)",
        )
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Topics, newest first. `author` filters to topics by that author or
    /// containing at least one block by that author.
    pub async fn list_note_topics(&self, author: Option<&str>) -> anyhow::Result<Vec<NoteTopic>> {
        let rows: Vec<TopicRow> = match author {
            Some(a) => {
                sqlx::query_as(&format!(
                    "{TOPIC_SELECT} WHERE t.author = ?1 OR EXISTS
                    (SELECT 1 FROM note_blocks b WHERE b.topic_id = t.id AND b.author = ?1)
                 ORDER BY t.updated_at DESC"
                ))
                .bind(a)
                .fetch_all(self.pool())
                .await?
            }
            None => {
                sqlx::query_as(&format!("{TOPIC_SELECT} ORDER BY t.updated_at DESC"))
                    .fetch_all(self.pool())
                    .await?
            }
        };
        Ok(rows
            .into_iter()
            .filter_map(|r| match r.into_topic() {
                Ok(t) => Some(t),
                Err(err) => {
                    tracing::warn!(error = %err, "note_topic.row_corrupt");
                    None
                }
            })
            .collect())
    }

    pub async fn get_note_topic(&self, id: Uuid) -> anyhow::Result<Option<NoteTopic>> {
        let row: Option<TopicRow> = sqlx::query_as(&format!("{TOPIC_SELECT} WHERE t.id = ?"))
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.map(TopicRow::into_topic).transpose()
    }

    pub async fn save_note_topic(&self, t: &NoteTopic) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO note_topics (id, title, author, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                updated_at = excluded.updated_at",
        )
        .bind(t.id.to_string())
        .bind(&t.title)
        .bind(&t.author)
        .bind(t.created_at.to_rfc3339())
        .bind(t.updated_at.to_rfc3339())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn delete_note_topic(&self, id: Uuid) -> anyhow::Result<bool> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("DELETE FROM note_blocks WHERE topic_id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        let res = sqlx::query("DELETE FROM note_topics WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn list_note_blocks(&self, topic_id: Uuid) -> anyhow::Result<Vec<NoteBlock>> {
        let rows: Vec<BlockRow> = sqlx::query_as(&format!(
            "{BLOCK_SELECT} WHERE topic_id = ? ORDER BY position, created_at"
        ))
        .bind(topic_id.to_string())
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| match r.into_block() {
                Ok(b) => Some(b),
                Err(err) => {
                    tracing::warn!(error = %err, "note_block.row_corrupt");
                    None
                }
            })
            .collect())
    }

    pub async fn get_note_block(&self, id: Uuid) -> anyhow::Result<Option<NoteBlock>> {
        let row: Option<BlockRow> = sqlx::query_as(&format!("{BLOCK_SELECT} WHERE id = ?"))
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.map(BlockRow::into_block).transpose()
    }

    pub async fn next_note_block_position(&self, topic_id: Uuid) -> anyhow::Result<i64> {
        let (max,): (Option<i64>,) =
            sqlx::query_as("SELECT MAX(position) FROM note_blocks WHERE topic_id = ?")
                .bind(topic_id.to_string())
                .fetch_one(self.pool())
                .await?;
        Ok(max.map_or(0, |m| m + 1))
    }

    /// Insert or replace a block and bump the topic's `updated_at`.
    pub async fn save_note_block(&self, b: &NoteBlock) -> anyhow::Result<()> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "INSERT INTO note_blocks
                (id, topic_id, kind, content, status, author, position, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                content = excluded.content,
                status = excluded.status,
                position = excluded.position,
                updated_at = excluded.updated_at",
        )
        .bind(b.id.to_string())
        .bind(b.topic_id.to_string())
        .bind(&b.kind)
        .bind(serde_json::to_string(&b.content)?)
        .bind(&b.status)
        .bind(&b.author)
        .bind(b.position)
        .bind(b.created_at.to_rfc3339())
        .bind(b.updated_at.to_rfc3339())
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE note_topics SET updated_at = ? WHERE id = ?")
            .bind(b.updated_at.to_rfc3339())
            .bind(b.topic_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_note_block(&self, id: Uuid) -> anyhow::Result<bool> {
        let res = sqlx::query("DELETE FROM note_blocks WHERE id = ?")
            .bind(id.to_string())
            .execute(self.pool())
            .await?;
        Ok(res.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn topic_and_blocks_roundtrip() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let storage = Storage::from_pool(pool);
        storage.migrate_notes().await.unwrap();
        let now = Utc::now();
        let t = NoteTopic {
            id: Uuid::now_v7(),
            title: "Research".into(),
            author: "agent".into(),
            created_at: now,
            updated_at: now,
            block_count: 0,
        };
        storage.save_note_topic(&t).await.unwrap();
        let b = NoteBlock {
            id: Uuid::now_v7(),
            topic_id: t.id,
            kind: "task".into(),
            content: serde_json::json!({"title": "Check"}),
            status: Some("todo".into()),
            author: "user".into(),
            position: storage.next_note_block_position(t.id).await.unwrap(),
            created_at: now,
            updated_at: now,
        };
        storage.save_note_block(&b).await.unwrap();

        assert_eq!(
            storage.list_note_topics(Some("user")).await.unwrap().len(),
            1
        );
        assert_eq!(
            storage
                .list_note_topics(Some("nobody"))
                .await
                .unwrap()
                .len(),
            0
        );
        let got = storage.get_note_topic(t.id).await.unwrap().unwrap();
        assert_eq!(got.block_count, 1);
        assert_eq!(
            storage.list_note_blocks(t.id).await.unwrap()[0]
                .status
                .as_deref(),
            Some("todo")
        );

        assert!(storage.delete_note_topic(t.id).await.unwrap());
        assert!(storage.list_note_blocks(t.id).await.unwrap().is_empty());
    }
}
