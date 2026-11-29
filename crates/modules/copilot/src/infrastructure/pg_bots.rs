//! sqlx adapter for `copilot.meeting_bots` (also the bot job queue).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use warptalk_db::map_sqlx_error;
use warptalk_kernel::{AppError, AppResult, RoomId, WorkspaceId};

use crate::application::ports::{BotRecord, BotRepo};
use crate::domain::bot::BotStatus;

pub struct PgBotRepo {
    pool: PgPool,
}

impl PgBotRepo {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

const COLS: &str = "id, workspace_id, room_id, requested_by, platform, meeting_url, bot_name, \
    status, status_detail, leave_requested, owns_session, worker_id, last_seen_at, joined_at, \
    ended_at, created_at, updated_at";

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    workspace_id: Uuid,
    room_id: Uuid,
    requested_by: Uuid,
    platform: String,
    meeting_url: String,
    bot_name: String,
    status: String,
    status_detail: Option<String>,
    leave_requested: bool,
    owns_session: bool,
    worker_id: Option<String>,
    last_seen_at: Option<DateTime<Utc>>,
    joined_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl Row {
    fn into_record(self) -> AppResult<BotRecord> {
        let status = BotStatus::parse(&self.status)
            .ok_or_else(|| AppError::internal(format!("unknown bot status {}", self.status)))?;
        Ok(BotRecord {
            id: self.id,
            workspace_id: self.workspace_id.into(),
            room_id: self.room_id.into(),
            requested_by: self.requested_by.into(),
            platform: self.platform,
            meeting_url: self.meeting_url,
            bot_name: self.bot_name,
            status,
            status_detail: self.status_detail,
            leave_requested: self.leave_requested,
            owns_session: self.owns_session,
            worker_id: self.worker_id,
            last_seen_at: self.last_seen_at,
            joined_at: self.joined_at,
            ended_at: self.ended_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

fn records(rows: Vec<Row>) -> AppResult<Vec<BotRecord>> {
    rows.into_iter().map(Row::into_record).collect()
}

#[async_trait]
impl BotRepo for PgBotRepo {
    async fn insert(&self, b: &BotRecord) -> AppResult<()> {
        sqlx::query(&format!(
            "INSERT INTO copilot.meeting_bots ({COLS}) VALUES \
             ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)"
        ))
        .bind(b.id)
        .bind(b.workspace_id.as_uuid())
        .bind(b.room_id.as_uuid())
        .bind(b.requested_by.as_uuid())
        .bind(&b.platform)
        .bind(&b.meeting_url)
        .bind(&b.bot_name)
        .bind(b.status.as_str())
        .bind(&b.status_detail)
        .bind(b.leave_requested)
        .bind(b.owns_session)
        .bind(&b.worker_id)
        .bind(b.last_seen_at)
        .bind(b.joined_at)
        .bind(b.ended_at)
        .bind(b.created_at)
        .bind(b.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn get(&self, id: Uuid) -> AppResult<Option<BotRecord>> {
        sqlx::query_as::<_, Row>(&format!(
            "SELECT {COLS} FROM copilot.meeting_bots WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx_error)?
        .map(Row::into_record)
        .transpose()
    }

    async fn list_for_room(&self, room: RoomId) -> AppResult<Vec<BotRecord>> {
        let rows = sqlx::query_as::<_, Row>(&format!(
            "SELECT {COLS} FROM copilot.meeting_bots WHERE room_id = $1 \
             ORDER BY created_at DESC LIMIT 50"
        ))
        .bind(room.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        records(rows)
    }

    async fn count_active(&self, ws: WorkspaceId) -> AppResult<i64> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM copilot.meeting_bots \
             WHERE workspace_id = $1 AND status NOT IN ('ended', 'failed')",
        )
        .bind(ws.as_uuid())
        .fetch_one(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        Ok(n)
    }

    async fn claim(&self, worker: &str, now: DateTime<Utc>) -> AppResult<Option<BotRecord>> {
        sqlx::query_as::<_, Row>(&format!(
            "UPDATE copilot.meeting_bots SET status = 'joining', worker_id = $1, \
                 last_seen_at = $2, updated_at = $2 \
             WHERE id = (SELECT id FROM copilot.meeting_bots WHERE status = 'queued' \
                         ORDER BY created_at FOR UPDATE SKIP LOCKED LIMIT 1) \
             RETURNING {COLS}"
        ))
        .bind(worker)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx_error)?
        .map(Row::into_record)
        .transpose()
    }

    async fn update(&self, b: &BotRecord) -> AppResult<()> {
        sqlx::query(
            "UPDATE copilot.meeting_bots SET status = $2, status_detail = $3, \
                 leave_requested = $4, worker_id = $5, last_seen_at = $6, joined_at = $7, \
                 ended_at = $8, updated_at = $9 \
             WHERE id = $1 AND workspace_id = $10",
        )
        .bind(b.id)
        .bind(b.status.as_str())
        .bind(&b.status_detail)
        .bind(b.leave_requested)
        .bind(&b.worker_id)
        .bind(b.last_seen_at)
        .bind(b.joined_at)
        .bind(b.ended_at)
        .bind(b.updated_at)
        .bind(b.workspace_id.as_uuid())
        .execute(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn stale(
        &self,
        seen_before: DateTime<Utc>,
        queued_before: DateTime<Utc>,
    ) -> AppResult<Vec<BotRecord>> {
        let rows = sqlx::query_as::<_, Row>(&format!(
            "SELECT {COLS} FROM copilot.meeting_bots \
             WHERE (status = 'queued' AND created_at < $2) \
                OR (status NOT IN ('queued', 'ended', 'failed') \
                    AND COALESCE(last_seen_at, created_at) < $1) \
             LIMIT 100"
        ))
        .bind(seen_before)
        .bind(queued_before)
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        records(rows)
    }
}
