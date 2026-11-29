//! Meeting bot use cases (WarpBot): a user invites a bot into a Google Meet for a copilot
//! session; a bot worker (`apps/meet-bot`) claims the job, reports progress and streams audio
//! through the session's audio socket as the inviting user.
//!
//! Workers authenticate with a shared service token (`MEET_BOT_SERVICE_TOKEN`), never with a
//! user's credentials. The `copilot.meeting_bots` table doubles as the job queue.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use warptalk_kernel::{AppError, AppResult, Clock, RoomId, UserId, WorkspaceId};

use super::ports::{BotRecord, BotRepo};
use super::service::{AudioTicket, CopilotService, CreateSession, SessionView};
use crate::domain::bot::{
    BotStatus, HEARTBEAT_TIMEOUT, MAX_ACTIVE_BOTS_PER_WORKSPACE, MeetingLinkError, QUEUE_TIMEOUT,
    clean_bot_name, clip_detail, parse_meeting_link,
};

pub struct InviteBot {
    pub workspace_id: WorkspaceId,
    pub meeting_url: String,
    /// Attach to this running session (the caller must host it); `None` creates one.
    pub session_id: Option<RoomId>,
    pub title: Option<String>,
    pub language_me: String,
    pub language_others: String,
    pub bot_name: Option<String>,
}

/// What a worker needs to run a claimed bot.
#[derive(Debug, Clone)]
pub struct BotJob {
    pub bot: BotRecord,
    pub language_me: String,
    pub language_others: String,
    pub host_name: String,
}

/// Answer to a worker's status report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportOutcome {
    /// The worker must hang up (user asked, or the bot is already over on our side).
    pub leave: bool,
    pub status: BotStatus,
}

pub struct BotService {
    repo: Arc<dyn BotRepo>,
    copilot: Arc<CopilotService>,
    clock: Arc<dyn Clock>,
    /// SHA-256 of the worker service token.
    token_digest: [u8; 32],
}

fn bot_not_found() -> AppError {
    AppError::not_found("Meeting bot not found")
}

fn digest(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

impl BotService {
    pub fn new(
        repo: Arc<dyn BotRepo>,
        copilot: Arc<CopilotService>,
        clock: Arc<dyn Clock>,
        service_token: &str,
    ) -> Self {
        Self {
            repo,
            copilot,
            clock,
            token_digest: digest(service_token),
        }
    }

    /// Constant-time check of a worker's token.
    pub fn check_worker_token(&self, presented: Option<&str>) -> AppResult<()> {
        let ok = presented.is_some_and(|t| {
            let d = digest(t);
            d.iter()
                .zip(self.token_digest.iter())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
        });
        if ok {
            Ok(())
        } else {
            Err(AppError::unauthorized("invalid bot service token"))
        }
    }

    // ------------------------------------------------------------ user side

    pub async fn invite(&self, user: UserId, req: InviteBot) -> AppResult<BotRecord> {
        let (platform, url) = parse_meeting_link(&req.meeting_url).map_err(|e| {
            let msg = match e {
                MeetingLinkError::Empty => "meetingUrl is required",
                MeetingLinkError::TooLong => "meetingUrl must be at most 1000 characters",
                MeetingLinkError::Unsupported => {
                    "WarpBot can join Google Meet links such as https://meet.google.com/abc-defg-hij"
                }
            };
            AppError::validation("UNSUPPORTED_MEETING_URL", msg)
        })?;
        let bot_name = clean_bot_name(req.bot_name.as_deref()).ok_or_else(|| {
            AppError::validation("INVALID_BOT_NAME", "botName must be at most 100 characters")
        })?;
        self.reap().await?;

        let (session, owns_session) = match req.session_id {
            Some(id) => {
                let v = self.copilot.get(id, user).await?;
                if v.record.host_id != user {
                    return Err(AppError::forbidden("Only the host can invite a bot"));
                }
                if v.status != "IN_PROGRESS" {
                    return Err(AppError::conflict(
                        "SESSION_NOT_IN_PROGRESS",
                        "The session is not in progress",
                    ));
                }
                if self
                    .repo
                    .list_for_room(id)
                    .await?
                    .iter()
                    .any(|b| !b.status.is_terminal())
                {
                    return Err(AppError::conflict(
                        "BOT_ALREADY_ACTIVE",
                        "A bot is already in this session",
                    ));
                }
                (v, false)
            }
            None => (self.create_session(user, &req, platform, &url).await?, true),
        };
        let ws = session.record.workspace_id;
        if ws != req.workspace_id {
            return Err(AppError::validation(
                "INVALID_SESSION",
                "the session belongs to another workspace",
            ));
        }
        if self.repo.count_active(ws).await? >= MAX_ACTIVE_BOTS_PER_WORKSPACE {
            if owns_session {
                self.end_session(session.record.room_id, user).await;
            }
            return Err(AppError::coded(
                429,
                "TOO_MANY_BOTS",
                format!("at most {MAX_ACTIVE_BOTS_PER_WORKSPACE} bots can run at once"),
            ));
        }
        let now = self.clock.now();
        let bot = BotRecord {
            id: Uuid::now_v7(),
            workspace_id: ws,
            room_id: session.record.room_id,
            requested_by: user,
            platform: platform.to_owned(),
            meeting_url: url,
            bot_name,
            status: BotStatus::Queued,
            status_detail: None,
            leave_requested: false,
            owns_session,
            worker_id: None,
            last_seen_at: None,
            joined_at: None,
            ended_at: None,
            created_at: now,
            updated_at: now,
        };
        if let Err(e) = self.repo.insert(&bot).await {
            if owns_session {
                self.end_session(bot.room_id, user).await;
            }
            return Err(e);
        }
        tracing::info!(bot = %bot.id, room = %bot.room_id, "meeting bot queued");
        Ok(bot)
    }

    async fn create_session(
        &self,
        user: UserId,
        req: &InviteBot,
        platform: &str,
        url: &str,
    ) -> AppResult<SessionView> {
        self.copilot
            .create(
                user,
                CreateSession {
                    workspace_id: req.workspace_id,
                    title: req.title.clone().or_else(|| Some("Google Meet".to_owned())),
                    platform: platform.to_owned(),
                    meeting_url: Some(url.to_owned()),
                    language_me: req.language_me.clone(),
                    language_others: req.language_others.clone(),
                    name_me: None,
                    name_others: None,
                },
            )
            .await
    }

    /// The bot, if the user may see its session (host, or workspace owner/admin).
    pub async fn get(&self, user: UserId, id: Uuid) -> AppResult<BotRecord> {
        self.reap().await?;
        let bot = self.repo.get(id).await?.ok_or_else(bot_not_found)?;
        self.copilot
            .get(bot.room_id, user)
            .await
            .map_err(|_| bot_not_found())?;
        Ok(bot)
    }

    /// Bots of a session the user may see, newest first.
    pub async fn list_for_session(&self, user: UserId, room: RoomId) -> AppResult<Vec<BotRecord>> {
        self.copilot.get(room, user).await?;
        self.reap().await?;
        self.repo.list_for_room(room).await
    }

    /// Ask the bot to leave. A bot nobody claimed yet ends at once. Idempotent.
    pub async fn leave(&self, user: UserId, id: Uuid) -> AppResult<BotRecord> {
        let mut bot = self.get(user, id).await?;
        if bot.status.is_terminal() {
            return Ok(bot);
        }
        let now = self.clock.now();
        bot.leave_requested = true;
        bot.updated_at = now;
        if bot.status == BotStatus::Queued {
            bot.status = BotStatus::Ended;
            bot.status_detail = Some("cancelled".into());
            bot.ended_at = Some(now);
            self.repo.update(&bot).await?;
            self.finish(&bot).await;
        } else {
            bot.status = BotStatus::Leaving;
            self.repo.update(&bot).await?;
        }
        Ok(bot)
    }

    // ------------------------------------------------------------ worker side

    /// Claim the oldest queued bot. `None` when the queue is empty.
    pub async fn claim(&self, worker: &str) -> AppResult<Option<BotJob>> {
        let worker = worker.trim();
        if worker.is_empty() || worker.len() > 100 {
            return Err(AppError::validation(
                "INVALID_WORKER_ID",
                "workerId must be 1..=100 characters",
            ));
        }
        self.reap().await?;
        // Skip (and fail) bots whose session ended while they were queued.
        for _ in 0..10 {
            let Some(bot) = self.repo.claim(worker, self.clock.now()).await? else {
                return Ok(None);
            };
            let detail = match self.copilot.get(bot.room_id, bot.requested_by).await {
                Ok(session) if session.status == "IN_PROGRESS" => {
                    tracing::info!(bot = %bot.id, worker, "meeting bot claimed");
                    return Ok(Some(BotJob {
                        language_me: session.record.language_me,
                        language_others: session.record.language_others,
                        host_name: session.record.name_me,
                        bot,
                    }));
                }
                Ok(_) => "session_ended".to_owned(),
                Err(e) => format!("session_unavailable: {}", e.code()),
            };
            self.report(bot.id, worker, BotStatus::Failed, Some(&detail))
                .await?;
        }
        Ok(None)
    }

    /// Progress / heartbeat from the worker that owns the bot. Reports for a bot that is
    /// already over are answered with `leave: true` rather than an error, so the worker hangs up.
    pub async fn report(
        &self,
        id: Uuid,
        worker: &str,
        next: BotStatus,
        detail: Option<&str>,
    ) -> AppResult<ReportOutcome> {
        let mut bot = self.repo.get(id).await?.ok_or_else(bot_not_found)?;
        if bot.worker_id.as_deref() != Some(worker.trim()) {
            return Err(AppError::conflict(
                "BOT_NOT_OWNED",
                "this bot is owned by another worker",
            ));
        }
        if bot.status.is_terminal() {
            return Ok(ReportOutcome {
                leave: true,
                status: bot.status,
            });
        }
        // While leaving, progress reports are heartbeats; only the end counts.
        let next = if bot.status == BotStatus::Leaving && !next.is_terminal() {
            BotStatus::Leaving
        } else {
            next
        };
        if !bot.status.can_become(next) {
            return Err(AppError::conflict(
                "INVALID_BOT_TRANSITION",
                format!("{} -> {}", bot.status.as_str(), next.as_str()),
            ));
        }
        let now = self.clock.now();
        let changed = bot.status != next;
        bot.status = next;
        if let Some(d) = clip_detail(detail) {
            bot.status_detail = Some(d);
        }
        bot.last_seen_at = Some(now);
        bot.updated_at = now;
        if next == BotStatus::InCall && bot.joined_at.is_none() {
            bot.joined_at = Some(now);
        }
        if next.is_terminal() {
            bot.ended_at = Some(now);
        }
        self.repo.update(&bot).await?;
        if changed {
            tracing::info!(bot = %bot.id, status = next.as_str(), detail = ?bot.status_detail, "meeting bot status");
        }
        if next.is_terminal() {
            self.finish(&bot).await;
        }
        Ok(ReportOutcome {
            leave: bot.leave_requested || next.is_terminal(),
            status: next,
        })
    }

    /// A one-time audio socket ticket for the bot's session, issued as the inviting user.
    /// Returns the session, its start time (commit offsets are relative to it) and the ticket.
    pub async fn audio_ticket(
        &self,
        id: Uuid,
        worker: &str,
    ) -> AppResult<(RoomId, DateTime<Utc>, AudioTicket)> {
        let bot = self.repo.get(id).await?.ok_or_else(bot_not_found)?;
        if bot.worker_id.as_deref() != Some(worker.trim()) {
            return Err(AppError::conflict(
                "BOT_NOT_OWNED",
                "this bot is owned by another worker",
            ));
        }
        if bot.status != BotStatus::InCall {
            return Err(AppError::conflict(
                "BOT_NOT_IN_CALL",
                "audio tickets are issued only while the bot is in the call",
            ));
        }
        let session = self.copilot.get(bot.room_id, bot.requested_by).await?;
        let t = self
            .copilot
            .issue_audio_ticket(bot.room_id, bot.requested_by)
            .await?;
        Ok((bot.room_id, session.started_at, t))
    }

    // ------------------------------------------------------------ housekeeping

    /// Fail bots whose worker went silent and queued bots nobody picked up.
    pub async fn reap(&self) -> AppResult<usize> {
        let now = self.clock.now();
        let seen_before = now - chrono::Duration::from_std(HEARTBEAT_TIMEOUT).unwrap_or_default();
        let queued_before = now - chrono::Duration::from_std(QUEUE_TIMEOUT).unwrap_or_default();
        let stale = self.repo.stale(seen_before, queued_before).await?;
        let n = stale.len();
        for mut bot in stale {
            let detail = if bot.status == BotStatus::Queued {
                "no_worker"
            } else {
                "worker_lost"
            };
            tracing::warn!(bot = %bot.id, status = bot.status.as_str(), detail, "reaping meeting bot");
            bot.status = BotStatus::Failed;
            bot.status_detail = Some(detail.into());
            bot.ended_at = Some(now);
            bot.updated_at = now;
            self.repo.update(&bot).await?;
            self.finish(&bot).await;
        }
        Ok(n)
    }

    /// A bot reached ended/failed: end the session it owns (summaries run on room end).
    async fn finish(&self, bot: &BotRecord) {
        if bot.owns_session {
            self.end_session(bot.room_id, bot.requested_by).await;
        }
    }

    async fn end_session(&self, room: RoomId, user: UserId) {
        if let Err(e) = self.copilot.end(room, user).await {
            tracing::warn!(%room, error = %e, "could not end the bot's session");
        }
    }
}

/// Used by tests and the HTTP layer to show elapsed time.
pub fn age_secs(now: DateTime<Utc>, since: Option<DateTime<Utc>>) -> Option<i64> {
    since.map(|s| (now - s).num_seconds().max(0))
}
