//! Billing metering consumer: `usage:events` -> rate card -> usage record + wallet debit.
//! Wallet debits only with `BILLING_CREDITS_ENABLED=true`; by default each event is recorded
//! with its estimated OpenAI cost (`details.costUsd`) and nothing is debited.
//! Idempotent per `event_id` (NFR-RL-04), so redelivery after a crash is harmless.

use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use sqlx::PgPool;
use warptalk_billing::application::metering::MeteringService;
use warptalk_billing::application::ports::WorkspaceAccess;
use warptalk_billing::application::service::BillingConfig;
use warptalk_billing::domain::{USAGE_STREAM, UsageEvent, openai_cost_usd};
use warptalk_billing::infrastructure::redis_state::RedisStateSink;
use warptalk_billing::{BillingDeps, BillingModule};
use warptalk_bus::{ConsumerConfig, HandlerError, StreamHandler, StreamMessage};
use warptalk_kernel::{AppResult, SystemClock, UserId, WorkspaceId, WorkspaceRole};

pub const METERING_GROUP: &str = "billing-metering";

/// The worker serves no HTTP, so nobody is a member.
struct NoAccess;

#[async_trait]
impl WorkspaceAccess for NoAccess {
    async fn member_role(&self, _: WorkspaceId, _: UserId) -> AppResult<Option<WorkspaceRole>> {
        Ok(None)
    }
}

pub struct MeteringHandler {
    metering: Arc<MeteringService>,
}

impl MeteringHandler {
    pub fn new(metering: Arc<MeteringService>) -> Self {
        Self { metering }
    }
}

#[async_trait]
impl StreamHandler for MeteringHandler {
    async fn handle(&self, msg: &StreamMessage) -> Result<(), HandlerError> {
        // A malformed entry can never succeed: dead-letter it instead of retrying.
        let event: UsageEvent = msg
            .json()
            .map_err(|e| HandlerError::Fatal(format!("bad usage event: {e}")))?;
        match self.metering.process(&event).await {
            Ok(out) => {
                if !out.duplicate {
                    tracing::info!(
                        workspace = %event.workspace_id, room = ?event.room_id,
                        feature = event.feature.as_str(), model = %event.model,
                        audio_ms = ?event.audio_ms, tokens_in = ?event.tokens_in,
                        tokens_out = ?event.tokens_out, cost_usd = ?openai_cost_usd(&event),
                        credits = out.credits, "usage metered"
                    );
                }
                Ok(())
            }
            Err(e) => Err(HandlerError::Retry(e.to_string())),
        }
    }
}

/// `BILLING_CREDITS_ENABLED` is `true` or `1` (default off: usage recorded, never debited).
pub fn credits_enabled() -> bool {
    std::env::var("BILLING_CREDITS_ENABLED")
        .is_ok_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
}

pub fn metering_consumer_config() -> ConsumerConfig {
    ConsumerConfig::new(USAGE_STREAM, METERING_GROUP)
}

pub async fn metering_consumer(
    pool: PgPool,
    redis_url: &str,
) -> anyhow::Result<(ConsumerConfig, Arc<dyn StreamHandler>)> {
    let redis = warptalk_bus::connect(redis_url)
        .await
        .context("connecting to Redis")?;
    let module = BillingModule::new(BillingDeps {
        pool,
        jwt: crate::dummy_jwt(),
        clock: Arc::new(SystemClock),
        access: Arc::new(NoAccess),
        gateway: None,
        state_sink: Some(Arc::new(RedisStateSink::new(redis))),
        config: BillingConfig {
            debit_credits: credits_enabled(),
            ..BillingConfig::default()
        },
    });
    Ok((
        metering_consumer_config(),
        Arc::new(MeteringHandler::new(module.metering())),
    ))
}
