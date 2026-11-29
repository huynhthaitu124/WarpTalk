//! HTTP surface of the copilot module.

mod audio_ws;
pub mod bots;
mod dto;
mod handlers;

use std::sync::Arc;

use axum::Router;
use axum::extract::FromRef;
use axum::routing::{get, post};
use warptalk_web::JwtKeys;

use crate::application::bots::BotService;
use crate::application::service::CopilotService;

#[derive(Clone)]
pub struct AppState {
    pub service: Arc<CopilotService>,
    pub jwt: JwtKeys,
    /// `None`: meeting bots are off (endpoints answer 503).
    pub bots: Option<Arc<BotService>>,
}

impl FromRef<AppState> for JwtKeys {
    fn from_ref(s: &AppState) -> JwtKeys {
        s.jwt.clone()
    }
}

/// Paths relative to `/api/v1`.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/copilot/sessions",
            post(handlers::create).get(handlers::list),
        )
        .route("/copilot/sessions/{id}", get(handlers::get_one))
        .route("/copilot/sessions/{id}/end", post(handlers::end))
        .route("/copilot/sessions/{id}/segments", post(handlers::ingest))
        .route(
            "/copilot/sessions/{id}/stt-token",
            post(handlers::stt_token),
        )
        .route(
            "/copilot/sessions/{id}/audio-ticket",
            post(handlers::audio_ticket),
        )
        .route("/copilot/sessions/{id}/audio", get(audio_ws::audio_ws))
        .route("/copilot/sessions/{id}/bots", get(bots::list_for_session))
        .route("/copilot/bots", post(bots::invite))
        .route("/copilot/bots/{id}", get(bots::get_one))
        .route("/copilot/bots/{id}/leave", post(bots::leave))
        .route("/copilot/internal/bots/claim", post(bots::claim))
        .route(
            "/copilot/internal/bots/{id}/status",
            post(bots::report_status),
        )
        .route(
            "/copilot/internal/bots/{id}/audio-ticket",
            post(bots::audio_ticket),
        )
        .with_state(state)
}
