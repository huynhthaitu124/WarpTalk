//! Copilot sessions for external meetings (ADR 0001): session lifecycle, transcript segment
//! ingest, ephemeral STT tokens (schema `copilot`).
//!
//! A session is a room of type `COPILOT_SESSION` owned by the room module (created through the
//! [`application::ports::SessionRooms`] port), so transcripts, follow-ups, suggestions and
//! access checks keep working keyed by the room id. This module owns the facts specific to a
//! session (platform, languages, speaker names) and writes segments to `stt:results` in the
//! pipeline's own contract.
//!
//! Layers: `domain` (pure rules), `application` (use cases and ports), `infrastructure`
//! (sqlx, Redis, OpenAI adapters), `http` (axum handlers and DTOs).

pub mod application;
pub mod domain;
pub mod http;
pub mod infrastructure;

use std::sync::Arc;

use sqlx::PgPool;
use warptalk_db::{Migration, ModuleMigrations};
use warptalk_kernel::Clock;
use warptalk_web::JwtKeys;

use application::ports::{
    RateLimiter, SegmentSink, SessionRepo, SessionRooms, SttTokenIssuer, WorkspaceMembers,
};
use application::service::CopilotService;
use infrastructure::pg_repo::PgSessionRepo;

pub const MIGRATIONS: ModuleMigrations = ModuleMigrations {
    module: "copilot",
    migrations: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "meeting_bots",
            sql: include_str!("../migrations/0002_meeting_bots.sql"),
        },
    ],
};

pub struct CopilotDeps {
    pub pool: PgPool,
    pub jwt: JwtKeys,
    pub clock: Arc<dyn Clock>,
    pub rooms: Arc<dyn SessionRooms>,
    pub members: Arc<dyn WorkspaceMembers>,
    /// Writes `stt:results`.
    pub sink: Arc<dyn SegmentSink>,
    pub stt_tokens: Arc<dyn SttTokenIssuer>,
    pub rate_limiter: Arc<dyn RateLimiter>,
}

/// Display names of a copilot session's two channels (what the transcript stores as speaker
/// names).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionNames {
    pub me: String,
    pub others: String,
}

/// Pool-only read facade for other modules / workers.
#[derive(Clone)]
pub struct CopilotQueries {
    repo: Arc<dyn SessionRepo>,
}

impl CopilotQueries {
    pub fn new(pool: PgPool) -> Self {
        Self {
            repo: Arc::new(PgSessionRepo::new(pool)),
        }
    }

    /// `None` when the room has no copilot session.
    pub async fn session_names(
        &self,
        room: warptalk_kernel::RoomId,
    ) -> warptalk_kernel::AppResult<Option<SessionNames>> {
        Ok(self.repo.get(room).await?.map(|s| SessionNames {
            me: s.name_me,
            others: s.name_others,
        }))
    }
}

pub struct CopilotModule {
    service: Arc<CopilotService>,
    jwt: JwtKeys,
    pool: PgPool,
    clock: Arc<dyn Clock>,
    /// Worker service token; `Some` enables meeting bots.
    bot_token: Option<String>,
}

impl CopilotModule {
    pub fn new(deps: CopilotDeps) -> Self {
        let repo: Arc<dyn SessionRepo> = Arc::new(PgSessionRepo::new(deps.pool.clone()));
        let service = Arc::new(CopilotService::new(
            repo,
            deps.rooms,
            deps.members,
            deps.sink,
            deps.stt_tokens,
            deps.rate_limiter,
            deps.clock.clone(),
        ));
        Self {
            service,
            jwt: deps.jwt,
            pool: deps.pool,
            clock: deps.clock,
            bot_token: None,
        }
    }

    /// Emit `usage:events` for accepted segments and gate `stt-token` on credits (billing).
    /// Without this call metering is off.
    pub fn with_metering(mut self, metering: application::ports::Metering) -> Self {
        match Arc::get_mut(&mut self.service) {
            Some(svc) => svc.set_metering(metering),
            None => tracing::error!("copilot service already shared; metering not enabled"),
        }
        self
    }

    /// Enable the server-side STT fallback: `POST .../audio-ticket` and the
    /// `GET .../audio` WebSocket (see `http::audio_ws`). Without it both answer 503
    /// `SERVER_STT_NOT_CONFIGURED`.
    pub fn with_server_stt(mut self, audio: application::audio::ServerAudio) -> Self {
        match Arc::get_mut(&mut self.service) {
            Some(svc) => svc.set_audio(audio),
            None => tracing::error!("copilot service already shared; server stt not enabled"),
        }
        self
    }

    /// Workspace glossary terms as vocabulary hints for STT providers.
    pub fn with_glossary(mut self, glossary: Arc<dyn application::ports::GlossaryTerms>) -> Self {
        match Arc::get_mut(&mut self.service) {
            Some(svc) => svc.set_glossary(glossary),
            None => tracing::error!("copilot service already shared; glossary not enabled"),
        }
        self
    }

    /// Enable meeting bots (WarpBot): users invite a bot into a Google Meet, bot workers
    /// (`apps/meet-bot`) authenticate with this service token (header `x-bot-token`).
    /// An empty token leaves bots off.
    pub fn with_meeting_bots(mut self, service_token: impl Into<String>) -> Self {
        let t = service_token.into();
        self.bot_token = (!t.trim().is_empty()).then_some(t);
        self
    }

    /// Routes relative to the API prefix (`/api/v1`), state applied.
    pub fn router(&self) -> axum::Router {
        let bots = self.bot_token.as_deref().map(|t| {
            Arc::new(application::bots::BotService::new(
                Arc::new(infrastructure::pg_bots::PgBotRepo::new(self.pool.clone())),
                self.service.clone(),
                self.clock.clone(),
                t,
            ))
        });
        http::router(http::AppState {
            service: self.service.clone(),
            jwt: self.jwt.clone(),
            bots,
        })
    }
}
