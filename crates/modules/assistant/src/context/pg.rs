//! Postgres [`RoomContextStore`] (`assistant.room_context`, `assistant.room_context_snippets`).

use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;
use warptalk_kernel::{RoomId, WorkspaceId};

use super::{LocalSnippet, MAX_PER_ROOM, RoomContextStore, StoreError, StoredSnippet};

#[derive(Clone)]
pub struct PgRoomContextStore {
    pool: PgPool,
}

impl PgRoomContextStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn e(err: sqlx::Error) -> StoreError {
    StoreError(err.to_string())
}

type Row = (String, i32, i32, String, String, i32, i64);

fn to_stored(r: Row) -> StoredSnippet {
    StoredSnippet {
        snippet: LocalSnippet {
            path: r.0,
            line_start: r.1.max(1) as u32,
            line_end: r.2.max(1) as u32,
            language: r.3,
            text: r.4,
        },
        hits: r.5,
        age_ms: r.6,
    }
}

const SELECT: &str = "SELECT path, line_start, line_end, language, text, hits, \
     (EXTRACT(EPOCH FROM (now() - last_seen_at)) * 1000)::bigint AS age_ms \
     FROM assistant.room_context_snippets WHERE room_id = $1";

#[async_trait]
impl RoomContextStore for PgRoomContextStore {
    async fn set_label(
        &self,
        ws: WorkspaceId,
        room: RoomId,
        label: Option<&str>,
    ) -> Result<(), StoreError> {
        match label {
            Some(l) => sqlx::query(
                "INSERT INTO assistant.room_context (room_id, workspace_id, label) VALUES ($1, $2, $3) \
                 ON CONFLICT (room_id) DO UPDATE SET label = EXCLUDED.label, updated_at = now()",
            )
            .bind(room.as_uuid())
            .bind(ws.as_uuid())
            .bind(l)
            .execute(&self.pool)
            .await
            .map_err(e)?,
            // Keep the row: it may also hold the meeting's document choice.
            None => sqlx::query(
                "UPDATE assistant.room_context SET label = NULL, updated_at = now() \
                 WHERE room_id = $1 AND workspace_id = $2",
            )
            .bind(room.as_uuid())
            .bind(ws.as_uuid())
            .execute(&self.pool)
            .await
            .map_err(e)?,
        };
        Ok(())
    }

    async fn label(&self, room: RoomId) -> Result<Option<String>, StoreError> {
        let row: Option<Option<String>> =
            sqlx::query_scalar("SELECT label FROM assistant.room_context WHERE room_id = $1")
                .bind(room.as_uuid())
                .fetch_optional(&self.pool)
                .await
                .map_err(e)?;
        Ok(row.flatten())
    }

    async fn set_documents(
        &self,
        ws: WorkspaceId,
        room: RoomId,
        ids: Option<&[Uuid]>,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO assistant.room_context (room_id, workspace_id, document_ids) VALUES ($1, $2, $3) \
             ON CONFLICT (room_id) DO UPDATE SET document_ids = EXCLUDED.document_ids, updated_at = now() \
             WHERE assistant.room_context.workspace_id = EXCLUDED.workspace_id",
        )
        .bind(room.as_uuid())
        .bind(ws.as_uuid())
        .bind(ids.map(<[Uuid]>::to_vec))
        .execute(&self.pool)
        .await
        .map_err(e)?;
        Ok(())
    }

    async fn documents(&self, room: RoomId) -> Result<Option<Vec<Uuid>>, StoreError> {
        let row: Option<Option<Vec<Uuid>>> = sqlx::query_scalar(
            "SELECT document_ids FROM assistant.room_context WHERE room_id = $1",
        )
        .bind(room.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(e)?;
        Ok(row.flatten())
    }

    async fn add(
        &self,
        ws: WorkspaceId,
        room: RoomId,
        query: &str,
        snippets: &[LocalSnippet],
    ) -> Result<usize, StoreError> {
        if snippets.is_empty() {
            return Ok(0);
        }
        let mut tx = self.pool.begin().await.map_err(e)?;
        for s in snippets {
            sqlx::query(
                "INSERT INTO assistant.room_context_snippets \
                 (id, workspace_id, room_id, path, line_start, line_end, language, text, query) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (room_id, path, line_start, line_end) DO UPDATE SET \
                 text = EXCLUDED.text, language = EXCLUDED.language, query = EXCLUDED.query, \
                 hits = assistant.room_context_snippets.hits + 1, last_seen_at = now()",
            )
            .bind(Uuid::now_v7())
            .bind(ws.as_uuid())
            .bind(room.as_uuid())
            .bind(&s.path)
            .bind(s.line_start as i32)
            .bind(s.line_end as i32)
            .bind(&s.language)
            .bind(&s.text)
            .bind(query)
            .execute(&mut *tx)
            .await
            .map_err(e)?;
        }
        sqlx::query(
            "DELETE FROM assistant.room_context_snippets WHERE room_id = $1 AND id NOT IN ( \
             SELECT id FROM assistant.room_context_snippets WHERE room_id = $1 \
             ORDER BY last_seen_at DESC LIMIT $2)",
        )
        .bind(room.as_uuid())
        .bind(MAX_PER_ROOM)
        .execute(&mut *tx)
        .await
        .map_err(e)?;
        tx.commit().await.map_err(e)?;
        Ok(snippets.len())
    }

    async fn recent(&self, room: RoomId, within_ms: i64) -> Result<Vec<StoredSnippet>, StoreError> {
        let sql = format!(
            "{SELECT} AND last_seen_at >= now() - make_interval(secs => $2::double precision / 1000) \
             ORDER BY last_seen_at DESC"
        );
        let rows: Vec<Row> = sqlx::query_as(&sql)
            .bind(room.as_uuid())
            .bind(within_ms as f64)
            .fetch_all(&self.pool)
            .await
            .map_err(e)?;
        Ok(rows.into_iter().map(to_stored).collect())
    }

    async fn all(&self, room: RoomId) -> Result<Vec<StoredSnippet>, StoreError> {
        let sql = format!("{SELECT} ORDER BY hits DESC, last_seen_at DESC");
        let rows: Vec<Row> = sqlx::query_as(&sql)
            .bind(room.as_uuid())
            .fetch_all(&self.pool)
            .await
            .map_err(e)?;
        Ok(rows.into_iter().map(to_stored).collect())
    }
}
