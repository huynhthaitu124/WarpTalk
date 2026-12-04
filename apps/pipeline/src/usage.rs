//! Usage metering: STT audio and MT tokens per room, published to `usage:events`.
//!
//! The worker's metering consumer prices each entry against the workspace rate card
//! (`subscription.usage_rate_card`) and debits the wallet; it is idempotent per `event_id`.
//! Recording happens on the hot path, so it only bumps counters under a mutex; a background
//! task folds them into one event per (room, feature, model) every [`FLUSH_EVERY`].
//!
//! The workspace of a room comes from its routes snapshot (`translationRoom:{id}:audio_routes`,
//! field `workspace_id`), read once and cached. Counts for a room whose workspace stays unknown
//! are kept for [`UNRESOLVED_TTL`] and then dropped with a warning (nobody to bill).
//!
//! STT is metered as the speech audio handed to the STT session: frames fed live, plus the
//! utterance audio at commit when nothing was fed for it. MT is metered from the token usage the
//! vendor reports (fallback attempts included).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;
use warptalk_contracts::events::AudioRoutesSnapshot;
use warptalk_contracts::keys;
use warptalk_kernel::RoomId;
use warptalk_mt::{
    BatchOutput, BatchRequest, MtError, TranslateOutput, TranslateRequest, Translator,
};
use warptalk_pipeline_runtime::{
    CommitRequest, SessionParams, SpeechToText, SttError, SttEvent, SttSession,
};

/// Stream the billing worker consumes (same name as in the assistant and billing modules).
pub const USAGE_STREAM: &str = "usage:events";
const USAGE_STREAM_MAXLEN: usize = 200_000;
/// How often counters become events.
pub const FLUSH_EVERY: Duration = Duration::from_secs(60);
/// Counts of a room whose workspace is still unknown after this long are dropped.
pub const UNRESOLVED_TTL: Duration = Duration::from_secs(600);
const SAMPLES_PER_MS: u64 = 16;

pub const FEATURE_STT: &str = "stt";
pub const FEATURE_MT: &str = "mt";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    room: String,
    feature: &'static str,
    model: String,
}

#[derive(Debug, Clone, Copy)]
struct Tally {
    samples: u64,
    tokens_in: u64,
    tokens_out: u64,
    first: Instant,
}

impl Tally {
    fn new(now: Instant) -> Self {
        Self {
            samples: 0,
            tokens_in: 0,
            tokens_out: 0,
            first: now,
        }
    }

    fn merge(&mut self, o: &Tally) {
        self.samples += o.samples;
        self.tokens_in += o.tokens_in;
        self.tokens_out += o.tokens_out;
        self.first = self.first.min(o.first);
    }
}

/// Wire shape of one `usage:events` entry (`billing::domain::UsageEvent`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct UsageEventWire {
    pub event_id: String,
    pub workspace_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<Uuid>,
    pub feature: &'static str,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<i64>,
    pub boundary: &'static str,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Default)]
struct State {
    pending: HashMap<Key, Tally>,
    workspaces: HashMap<String, Uuid>,
}

/// Collects usage and publishes it. `redis: None` keeps everything in memory (tests, bench).
pub struct UsageMeter {
    state: Mutex<State>,
    redis: Option<redis::aio::ConnectionManager>,
}

impl UsageMeter {
    pub fn new(redis: Option<redis::aio::ConnectionManager>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            redis,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, key: Key, f: impl FnOnce(&mut Tally)) {
        let now = Instant::now();
        let mut st = self.lock();
        f(st.pending.entry(key).or_insert_with(|| Tally::new(now)));
    }

    /// 16 kHz samples sent to STT for `room`.
    pub fn record_audio(&self, room: &str, model: &str, samples: u64) {
        if samples == 0 {
            return;
        }
        self.add(
            Key {
                room: room.to_string(),
                feature: FEATURE_STT,
                model: model.to_string(),
            },
            |t| t.samples += samples,
        );
    }

    /// Tokens billed by the MT vendor for `room`.
    pub fn record_tokens(&self, room: &str, model: &str, input: u64, output: u64) {
        if input == 0 && output == 0 {
            return;
        }
        self.add(
            Key {
                room: room.to_string(),
                feature: FEATURE_MT,
                model: model.to_string(),
            },
            |t| {
                t.tokens_in += input;
                t.tokens_out += output;
            },
        );
    }

    /// Known workspace of a room (skips the Redis lookup).
    pub fn set_workspace(&self, room: &str, workspace: Uuid) {
        self.lock().workspaces.insert(room.to_string(), workspace);
    }

    /// Takes every count whose room has a workspace and turns it into events. Counts of rooms
    /// without one are put back, or dropped once older than [`UNRESOLVED_TTL`].
    pub fn take_events(&self, now: Instant) -> Vec<UsageEventWire> {
        let mut st = self.lock();
        let pending = std::mem::take(&mut st.pending);
        let mut out = Vec::new();
        for (key, tally) in pending {
            let Some(ws) = st.workspaces.get(&key.room).copied() else {
                if now.saturating_duration_since(tally.first) >= UNRESOLVED_TTL {
                    warn!(room = %key.room, feature = key.feature, model = %key.model,
                        samples = tally.samples, tokens_in = tally.tokens_in,
                        tokens_out = tally.tokens_out,
                        "usage dropped: room has no workspace");
                } else {
                    st.pending
                        .entry(key)
                        .and_modify(|t| t.merge(&tally))
                        .or_insert(tally);
                }
                continue;
            };
            let audio =
                (key.feature == FEATURE_STT).then_some((tally.samples / SAMPLES_PER_MS) as i64);
            let tokens = key.feature == FEATURE_MT;
            out.push(UsageEventWire {
                event_id: Uuid::now_v7().to_string(),
                workspace_id: ws,
                room_id: Uuid::parse_str(&key.room).ok(),
                feature: key.feature,
                model: key.model,
                audio_ms: audio,
                tokens_in: tokens.then_some(tally.tokens_in as i64),
                tokens_out: tokens.then_some(tally.tokens_out as i64),
                boundary: "platform",
                occurred_at: Utc::now(),
            });
        }
        out
    }

    /// Rooms with counts but no known workspace.
    fn unresolved_rooms(&self) -> Vec<String> {
        let st = self.lock();
        let mut rooms: Vec<String> = st
            .pending
            .keys()
            .filter(|k| !st.workspaces.contains_key(&k.room))
            .map(|k| k.room.clone())
            .collect();
        rooms.sort();
        rooms.dedup();
        rooms
    }

    async fn resolve_workspaces(&self, conn: &mut redis::aio::ConnectionManager) {
        for room in self.unresolved_rooms() {
            let Ok(id) = room.parse::<RoomId>() else {
                continue;
            };
            let raw: Option<String> = match redis::cmd("GET")
                .arg(keys::audio_routes(id))
                .query_async(conn)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    debug!(%room, error = %e, "usage: routes snapshot unreadable");
                    continue;
                }
            };
            let ws = raw
                .and_then(|r| serde_json::from_str::<AudioRoutesSnapshot>(&r).ok())
                .and_then(|s| s.workspace_id);
            if let Some(ws) = ws {
                self.set_workspace(&room, ws.as_uuid());
            }
        }
    }

    /// Publishes everything billable now. Events that fail to publish are logged and lost
    /// (the next flush carries only new counts), like the assistant's usage sink.
    pub async fn flush(&self) {
        let Some(redis) = &self.redis else {
            return;
        };
        let mut conn = redis.clone();
        self.resolve_workspaces(&mut conn).await;
        for ev in self.take_events(Instant::now()) {
            if let Err(e) =
                warptalk_bus::xadd_json(&mut conn, USAGE_STREAM, &ev, USAGE_STREAM_MAXLEN).await
            {
                metrics::counter!("warptalk_usage_publish_failures_total").increment(1);
                warn!(error = %e, feature = ev.feature, model = %ev.model,
                    "could not publish usage event");
            }
        }
    }

    /// Flushes every `every` until the meter is dropped.
    pub fn spawn_flusher(self: &Arc<Self>, every: Duration) {
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(m) = weak.upgrade() else { break };
                m.flush().await;
            }
        });
    }
}

/// [`SpeechToText`] decorator that meters the audio of every session.
pub struct MeteredStt {
    inner: Arc<dyn SpeechToText>,
    meter: Arc<UsageMeter>,
    model: String,
}

impl MeteredStt {
    pub fn new(inner: Arc<dyn SpeechToText>, meter: Arc<UsageMeter>, model: String) -> Self {
        Self {
            inner,
            meter,
            model,
        }
    }
}

#[async_trait]
impl SpeechToText for MeteredStt {
    async fn open_session(
        &self,
        params: SessionParams,
        sink: mpsc::Sender<SttEvent>,
    ) -> Result<Box<dyn SttSession>, SttError> {
        let room = params.room.clone();
        let inner = self.inner.open_session(params, sink).await?;
        Ok(Box::new(MeteredSession {
            inner,
            meter: self.meter.clone(),
            room,
            model: self.model.clone(),
            samples: 0,
        }))
    }
}

struct MeteredSession {
    inner: Box<dyn SttSession>,
    meter: Arc<UsageMeter>,
    room: String,
    model: String,
    /// Fed since the last hand-off to the meter.
    samples: u64,
}

impl MeteredSession {
    fn settle(&mut self) {
        let n = std::mem::take(&mut self.samples);
        self.meter.record_audio(&self.room, &self.model, n);
    }
}

#[async_trait]
impl SttSession for MeteredSession {
    async fn feed(&mut self, pcm_16k: &[f32]) -> Result<(), SttError> {
        self.samples += pcm_16k.len() as u64;
        self.inner.feed(pcm_16k).await
    }

    async fn commit(&mut self, req: CommitRequest) -> Result<(), SttError> {
        if req.streamed_samples == 0 {
            self.samples += req.utterance.audio.len() as u64;
        }
        self.settle();
        self.inner.commit(req).await
    }

    async fn discard(&mut self) -> Result<(), SttError> {
        self.settle();
        self.inner.discard().await
    }

    async fn close(mut self: Box<Self>) {
        self.settle();
        self.inner.close().await;
    }
}

/// [`Translator`] decorator for one room: meters the tokens of every call.
pub struct MeteredTranslator {
    inner: Arc<dyn Translator>,
    meter: Arc<UsageMeter>,
    room: String,
}

impl MeteredTranslator {
    pub fn new(inner: Arc<dyn Translator>, meter: Arc<UsageMeter>, room: String) -> Self {
        Self { inner, meter, room }
    }
}

#[async_trait]
impl Translator for MeteredTranslator {
    async fn translate(&self, req: &TranslateRequest) -> Result<TranslateOutput, MtError> {
        let out = self.inner.translate(req).await?;
        self.meter
            .record_tokens(&self.room, &out.model, out.usage.input, out.usage.output);
        Ok(out)
    }

    async fn translate_batch(&self, req: &BatchRequest) -> Result<BatchOutput, MtError> {
        let out = self.inner.translate_batch(req).await?;
        self.meter
            .record_tokens(&self.room, &out.model, out.usage.input, out.usage.output);
        Ok(out)
    }

    async fn polish(&self, text: &str, language: &str) -> Result<String, MtError> {
        self.inner.polish(text, language).await
    }

    fn prewarm(&self) {
        self.inner.prewarm();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ROOM: &str = "0190c4a0-0000-7000-8000-000000000001";

    #[test]
    fn folds_counts_into_one_event_per_room_feature_model() {
        let m = UsageMeter::new(None);
        m.record_audio(ROOM, "stt-m", 16_000);
        m.record_audio(ROOM, "stt-m", 8_000);
        m.record_tokens(ROOM, "mt-m", 100, 40);
        m.record_tokens(ROOM, "mt-m", 20, 5);
        let ws = Uuid::now_v7();
        m.set_workspace(ROOM, ws);
        let mut evs = m.take_events(Instant::now());
        evs.sort_by_key(|e| e.feature);
        assert_eq!(evs.len(), 2);
        let (mt, stt) = (&evs[0], &evs[1]);
        assert_eq!(stt.feature, "stt");
        assert_eq!(stt.audio_ms, Some(1_500));
        assert_eq!(stt.tokens_in, None);
        assert_eq!(stt.workspace_id, ws);
        assert_eq!(stt.room_id, Some(Uuid::parse_str(ROOM).unwrap()));
        assert_eq!(mt.feature, "mt");
        assert_eq!((mt.tokens_in, mt.tokens_out), (Some(120), Some(45)));
        assert_eq!(mt.audio_ms, None);
        assert!(
            m.take_events(Instant::now()).is_empty(),
            "counts are taken once"
        );
    }

    #[test]
    fn unknown_workspace_waits_then_drops() {
        let m = UsageMeter::new(None);
        m.record_tokens(ROOM, "mt-m", 10, 10);
        assert!(m.take_events(Instant::now()).is_empty());
        assert_eq!(m.unresolved_rooms(), vec![ROOM.to_string()]);
        // Resolved later: the held counts are billed.
        m.set_workspace(ROOM, Uuid::now_v7());
        assert_eq!(m.take_events(Instant::now()).len(), 1);
        // Never resolved: dropped after the TTL.
        let other = "0190c4a0-0000-7000-8000-000000000002";
        m.record_tokens(other, "mt-m", 10, 10);
        let later = Instant::now() + UNRESOLVED_TTL + Duration::from_secs(1);
        assert!(m.take_events(later).is_empty());
        assert!(m.unresolved_rooms().is_empty());
    }

    #[test]
    fn wire_shape_matches_the_billing_event() {
        let m = UsageMeter::new(None);
        m.record_audio(ROOM, "gpt-4o-mini-transcribe", 32_000);
        m.set_workspace(ROOM, Uuid::now_v7());
        let ev = m.take_events(Instant::now()).pop().unwrap();
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["feature"], "stt");
        assert_eq!(v["boundary"], "platform");
        assert_eq!(v["audio_ms"], 2_000);
        assert!(v.get("tokens_in").is_none());
    }
}
