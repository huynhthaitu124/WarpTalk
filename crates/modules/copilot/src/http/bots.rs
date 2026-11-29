//! Meeting bot (WarpBot) endpoints.
//!
//! User side (JWT): invite, get, list per session, leave.
//! Worker side (`x-bot-token` service token): claim, status/heartbeat, audio ticket.

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use warptalk_kernel::{AppError, AppResult, RoomId};
use warptalk_web::extract::{Json, Path};
use warptalk_web::{ApiResult, AuthUser};

use super::AppState;
use super::dto::{AudioTicketResponse, LanguagesBody};
use crate::application::bots::{BotJob, BotService, InviteBot};
use crate::application::ports::BotRecord;
use crate::domain::bot::BotStatus;

pub const BOT_TOKEN_HEADER: &str = "x-bot-token";

fn bots(s: &AppState) -> AppResult<&BotService> {
    s.bots.as_deref().ok_or_else(|| {
        AppError::coded(
            503,
            "MEETING_BOTS_NOT_CONFIGURED",
            "meeting bots are not enabled on this server",
        )
    })
}

fn worker_auth<'a>(s: &'a AppState, headers: &HeaderMap) -> AppResult<&'a BotService> {
    let b = bots(s)?;
    b.check_worker_token(headers.get(BOT_TOKEN_HEADER).and_then(|v| v.to_str().ok()))?;
    Ok(b)
}

// ------------------------------------------------------------------ DTOs

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteBotRequest {
    pub workspace_id: Uuid,
    pub meeting_url: String,
    pub session_id: Option<Uuid>,
    pub title: Option<String>,
    /// Required when no `sessionId` is given.
    pub languages: Option<LanguagesBody>,
    pub bot_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotDto {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub session_id: Uuid,
    pub platform: String,
    pub meeting_url: String,
    pub bot_name: String,
    pub status: &'static str,
    pub status_detail: Option<String>,
    pub leave_requested: bool,
    pub owns_session: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub joined_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<BotRecord> for BotDto {
    fn from(b: BotRecord) -> Self {
        Self {
            id: b.id,
            workspace_id: b.workspace_id.as_uuid(),
            session_id: b.room_id.as_uuid(),
            platform: b.platform,
            meeting_url: b.meeting_url,
            bot_name: b.bot_name,
            status: b.status.as_str(),
            status_detail: b.status_detail,
            leave_requested: b.leave_requested,
            owns_session: b.owns_session,
            last_seen_at: b.last_seen_at,
            joined_at: b.joined_at,
            ended_at: b.ended_at,
            created_at: b.created_at,
            updated_at: b.updated_at,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotListDto {
    pub items: Vec<BotDto>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimRequest {
    pub worker_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobDto {
    pub bot: BotDto,
    pub language_me: String,
    pub language_others: String,
    pub host_name: String,
}

impl From<BotJob> for JobDto {
    fn from(j: BotJob) -> Self {
        Self {
            bot: j.bot.into(),
            language_me: j.language_me,
            language_others: j.language_others,
            host_name: j.host_name,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusRequest {
    pub worker_id: String,
    pub status: String,
    pub detail: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusResponse {
    pub leave: bool,
    pub status: &'static str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRequest {
    pub worker_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotTicketResponse {
    pub session_id: Uuid,
    pub session_started_at: DateTime<Utc>,
    #[serde(flatten)]
    pub ticket: AudioTicketResponse,
}

// ------------------------------------------------------------------ user side

pub async fn invite(
    State(s): State<AppState>,
    auth: AuthUser,
    Json(req): Json<InviteBotRequest>,
) -> AppResult<(StatusCode, Json<BotDto>)> {
    let b = bots(&s)?;
    let (language_me, language_others) = match (req.languages, req.session_id) {
        (Some(l), _) => (l.me, l.others),
        (None, Some(_)) => (String::new(), String::new()),
        (None, None) => {
            return Err(AppError::validation(
                "LANGUAGES_REQUIRED",
                "languages is required when sessionId is not given",
            ));
        }
    };
    let bot = b
        .invite(
            auth.user_id(),
            InviteBot {
                workspace_id: req.workspace_id.into(),
                meeting_url: req.meeting_url,
                session_id: req.session_id.map(RoomId::from_uuid),
                title: req.title,
                language_me,
                language_others,
                bot_name: req.bot_name,
            },
        )
        .await?;
    Ok((StatusCode::CREATED, Json(bot.into())))
}

pub async fn get_one(
    State(s): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<BotDto> {
    Ok(axum::Json(bots(&s)?.get(auth.user_id(), id).await?.into()))
}

pub async fn list_for_session(
    State(s): State<AppState>,
    auth: AuthUser,
    Path(id): Path<RoomId>,
) -> ApiResult<BotListDto> {
    let items = bots(&s)?.list_for_session(auth.user_id(), id).await?;
    Ok(axum::Json(BotListDto {
        items: items.into_iter().map(Into::into).collect(),
    }))
}

pub async fn leave(
    State(s): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<BotDto> {
    Ok(axum::Json(
        bots(&s)?.leave(auth.user_id(), id).await?.into(),
    ))
}

// ------------------------------------------------------------------ worker side

pub async fn claim(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ClaimRequest>,
) -> AppResult<Response> {
    let b = worker_auth(&s, &headers)?;
    Ok(match b.claim(&req.worker_id).await? {
        Some(job) => axum::Json(JobDto::from(job)).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

pub async fn report_status(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<StatusRequest>,
) -> ApiResult<StatusResponse> {
    let b = worker_auth(&s, &headers)?;
    let status = BotStatus::parse(&req.status)
        .ok_or_else(|| AppError::validation("INVALID_BOT_STATUS", "unknown status"))?;
    let out = b
        .report(id, &req.worker_id, status, req.detail.as_deref())
        .await?;
    Ok(axum::Json(StatusResponse {
        leave: out.leave,
        status: out.status.as_str(),
    }))
}

pub async fn audio_ticket(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<WorkerRequest>,
) -> AppResult<Response> {
    let b = worker_auth(&s, &headers)?;
    let (room, started, t) = b.audio_ticket(id, &req.worker_id).await?;
    let mut resp = axum::Json(BotTicketResponse {
        session_id: room.as_uuid(),
        session_started_at: started,
        ticket: t.into(),
    })
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}
