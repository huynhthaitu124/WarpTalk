//! [`OpenAiRealtimeStt`]: the `SpeechToText` implementation over the Realtime WebSocket.
//!
//! One claimed socket = one speaker session. Two halves:
//! - the **writer** (inside [`SttSession`] methods): `feed` appends base64 pcm16 24 kHz,
//!   `commit` issues `input_audio_buffer.commit` and returns immediately;
//! - the **reader task**: parses server events into [`TurnMachine`] and forwards its output
//!   (early sentences, remainder, `UtteranceDone`) to the runtime sink.
//!
//! The reader is told about each commit (over an unbounded channel, *before* the commit is
//! written) so `committed` events can be matched to commits in order.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::Message;
use tracing::{debug, warn};
use warptalk_audio::{SAMPLE_RATE_16K, f32_to_i16, resample};

use crate::context::{RollingContext, compose_prompt, languages_line};
use crate::final_pass::{FinalPass, accept, echoes};
use crate::upsample::Upsampler16To24;
use warptalk_pipeline_runtime::{
    CommitRequest, SessionParams, SpeechToText, SttError, SttEvent, SttMode, SttSegment, SttSession,
};

use crate::config::{OpenAiSttConfig, base_language};
use crate::pool::{WarmPool, WsStream};
use crate::protocol::{
    ClientEvent, REALTIME_SAMPLE_RATE, ServerEvent, SessionConfig, TranscriptionConfig,
};
use crate::turns::{Out, TurnMachine};

/// Samples (16 kHz) per `append` message: 1 s, a multiple of the 3:2 resampling ratio.
const APPEND_CHUNK_SAMPLES: usize = 16_000;

pub struct OpenAiRealtimeStt {
    cfg: Arc<OpenAiSttConfig>,
    pool: Arc<WarmPool>,
    final_pass: Option<Arc<FinalPass>>,
}

impl OpenAiRealtimeStt {
    pub fn new(cfg: OpenAiSttConfig) -> Self {
        let cfg = Arc::new(cfg);
        let pool = WarmPool::new(cfg.clone());
        let final_pass = FinalPass::from_config(&cfg).map(Arc::new);
        if let Some(f) = &final_pass {
            tracing::info!(model = f.model(), "stt final re-transcription on");
        }
        Self {
            cfg,
            pool,
            final_pass,
        }
    }

    /// Fills the pool; call once at startup so the first speaker finds warm sockets.
    pub async fn warm_up(&self) -> usize {
        self.pool.warm_up().await
    }

    pub fn pool(&self) -> &Arc<WarmPool> {
        &self.pool
    }

    pub fn config(&self) -> &OpenAiSttConfig {
        &self.cfg
    }

    /// The `session.update` for a speaker.
    pub fn session_config(&self, lang: Option<&str>) -> SessionConfig {
        self.session_config_with(lang, &SessionHints::default())
    }

    /// Like [`Self::session_config`] with extra hints: more expected languages (plural-hint
    /// models only; single-hint models get the primary) and a vocabulary prompt.
    pub fn session_config_with(&self, lang: Option<&str>, hints: &SessionHints) -> SessionConfig {
        // The realtime API takes ISO-639-1 codes only ("en", not "en-US"): a region tag is
        // rejected with `invalid_value` and the session then transcribes nothing.
        let lang = lang
            .or(self.cfg.language_hint.as_deref())
            .map(base_language);
        let lang = lang.as_deref();
        let extras: Vec<String> = hints.languages.iter().map(|l| base_language(l)).collect();
        let mut t = TranscriptionConfig {
            model: self.cfg.model.clone(),
            prompt: hints.prompt.clone().filter(|p| !p.trim().is_empty()),
            ..TranscriptionConfig::default()
        };
        if let Some(l) = lang.filter(|l| *l != "auto") {
            if self.cfg.uses_plural_languages() {
                // Declared language first; English stays expected so embedded English product
                // terms are not forced into a phonetic rendering (upstream finding).
                t.languages.push(l.to_string());
                for extra in &extras {
                    if extra != l && !t.languages.contains(extra) {
                        t.languages.push(extra.clone());
                    }
                }
                if l != "en" && !t.languages.iter().any(|x| x == "en") {
                    t.languages.push("en".into());
                }
            } else {
                t.language = Some(l.to_string());
            }
        } else if self.cfg.uses_plural_languages() && extras.len() >= 2 {
            // Auto-detect: a set of the meeting's languages helps code-switching, but a single
            // one would pin the speaker to it (a room read in English, spoken in Vietnamese).
            for extra in extras {
                if !t.languages.contains(&extra) {
                    t.languages.push(extra);
                }
            }
        }
        SessionConfig::transcription(t, self.cfg.wants_logprobs())
    }

    /// `open_session` with [`SessionHints`] (the plain trait method uses the defaults).
    pub async fn open_session_with(
        &self,
        params: SessionParams,
        sink: mpsc::Sender<SttEvent>,
        hints: &SessionHints,
    ) -> Result<Box<dyn SttSession>, SttError> {
        let socket = self.pool.claim().await?;
        let (mut writer, reader_half) = socket.ws.split();
        let lang = params.lang_hint.or_else(|| self.cfg.language_hint.clone());
        // The room's declared languages join the caller's hints (code-switching set, prompt
        // language line and guard), so recognition is biased before the first word is heard.
        let mut hints = hints.clone();
        for l in &params.languages {
            if !hints.languages.contains(l) {
                hints.languages.push(l.clone());
            }
        }
        let config = self.session_config_with(lang.as_deref(), &hints);
        let turns = TurnMachine::new(self.cfg.logprob_filter()).with_declared(&hints.languages);
        // Fire-and-forget: the server applies events in order, so audio may follow directly.
        send_event(
            &mut writer,
            &ClientEvent::SessionUpdate {
                session: config.clone(),
            },
        )
        .await?;
        let mut rolling = RollingContext::default();
        rolling.set_languages(turns.meeting_languages());
        let context = Arc::new(Mutex::new(rolling));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let dead = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn(read_loop(
            reader_half,
            cmd_rx,
            sink,
            turns,
            self.cfg.event_timeout(),
            dead.clone(),
            context.clone(),
            self.final_pass.is_some(),
        ));
        Ok(Box::new(OpenAiSession {
            writer,
            cmd: cmd_tx,
            reader,
            dead,
            lang,
            event_timeout: self.cfg.event_timeout(),
            base_prompt: config.audio.input.transcription.prompt.clone(),
            config,
            context,
            sent_context: 0,
            upsampler: Upsampler16To24::new(),
            final_pass: self.final_pass.clone(),
        }))
    }
}

/// Optional per-session hints beyond the single language of `SessionParams`.
#[derive(Debug, Clone, Default)]
pub struct SessionHints {
    /// Other languages to expect (code-switching), base codes.
    pub languages: Vec<String>,
    /// Vocabulary / glossary prompt.
    pub prompt: Option<String>,
}

enum ReaderCmd {
    /// Language hint, speech ms, and the turn's final re-transcription (when on).
    Commit(Option<String>, Option<u32>, Option<FinalJob>),
    /// Stop once every outstanding commit has finished.
    Shutdown,
}

struct OpenAiSession {
    writer: SplitSink<WsStream, Message>,
    cmd: mpsc::UnboundedSender<ReaderCmd>,
    reader: JoinHandle<()>,
    dead: Arc<AtomicBool>,
    lang: Option<String>,
    event_timeout: Duration,
    /// The session's `session.update`, resent with a fresh prompt as the context grows.
    config: SessionConfig,
    /// Vocabulary prompt the session was opened with (kept in front of the context).
    base_prompt: Option<String>,
    /// The speaker's recent transcript, filled by the reader (see [`crate::context`]).
    context: Arc<Mutex<RollingContext>>,
    /// Context version last sent to the server.
    sent_context: u64,
    /// Continuous 16 -> 24 kHz resampling across frames.
    upsampler: Upsampler16To24,
    final_pass: Option<Arc<FinalPass>>,
}

type FinalJob = JoinHandle<Option<String>>;

#[async_trait]
impl SpeechToText for OpenAiRealtimeStt {
    async fn open_session(
        &self,
        params: SessionParams,
        sink: mpsc::Sender<SttEvent>,
    ) -> Result<Box<dyn SttSession>, SttError> {
        self.open_session_with(params, sink, &SessionHints::default())
            .await
    }
}

async fn send_event(
    w: &mut SplitSink<WsStream, Message>,
    ev: &ClientEvent,
) -> Result<(), SttError> {
    let json = serde_json::to_string(ev).map_err(|e| SttError::Protocol(e.to_string()))?;
    w.send(Message::Text(json.into()))
        .await
        .map_err(|e| SttError::Other(format!("ws send: {e}")))
}

/// 16 kHz f32 -> base64 of little-endian pcm16 at 24 kHz.
pub fn encode_pcm16_24k(pcm_16k: &[f32]) -> String {
    encode_pcm16(&resample(pcm_16k, SAMPLE_RATE_16K, REALTIME_SAMPLE_RATE))
}

/// 24 kHz f32 -> base64 of little-endian pcm16.
fn encode_pcm16(up: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(up.len() * 2);
    for s in f32_to_i16(up) {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    B64.encode(bytes)
}

impl OpenAiSession {
    fn check_alive(&self) -> Result<(), SttError> {
        if self.dead.load(Ordering::Relaxed) || self.reader.is_finished() {
            Err(SttError::Closed)
        } else {
            Ok(())
        }
    }

    async fn append(&mut self, pcm_16k: &[f32]) -> Result<(), SttError> {
        for chunk in pcm_16k.chunks(APPEND_CHUNK_SAMPLES) {
            let audio = encode_pcm16(&self.upsampler.process(chunk));
            send_event(&mut self.writer, &ClientEvent::Append { audio }).await?;
        }
        Ok(())
    }

    /// After a commit: if the speaker's transcript moved on since the last prompt, send it
    /// as the prompt so the next utterance is transcribed as the continuation of what came before.
    async fn refresh_prompt(&mut self) -> Result<(), SttError> {
        let (version, tail, langs) = {
            let mut c = self.context.lock().unwrap_or_else(PoisonError::into_inner);
            let tail = c.snapshot(Instant::now());
            (c.version(), tail, languages_line(c.languages()))
        };
        if version == self.sent_context {
            return Ok(());
        }
        self.sent_context = version;
        let mut session = self.config.clone();
        let base = [self.base_prompt.as_deref().unwrap_or(""), &langs]
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        session.audio.input.transcription.prompt = compose_prompt(Some(&base), &tail);
        send_event(&mut self.writer, &ClientEvent::SessionUpdate { session }).await
    }
}

#[async_trait]
impl SttSession for OpenAiSession {
    async fn feed(&mut self, pcm_16k: &[f32]) -> Result<(), SttError> {
        self.check_alive()?;
        self.append(pcm_16k).await
    }

    async fn commit(&mut self, req: CommitRequest) -> Result<(), SttError> {
        self.check_alive()?;
        // Nothing was streamed (closed-chunk mode, or live streaming failed): send it all now.
        if req.mode == SttMode::ClosedChunk || req.streamed_samples == 0 {
            let audio = req.utterance.audio.clone();
            self.append(&audio).await?;
        }
        let hint = req.utterance.lang.clone().or_else(|| self.lang.clone());
        let job = self.final_pass.clone().map(|fp| {
            let audio = req.utterance.audio.clone();
            let language = hint.as_deref().map(base_language);
            // Vocabulary only: given the transcript so far as a prompt, the file model echoes
            // it back ("a little bit of prose required" three times) and drops the new words.
            let prompt = self.base_prompt.clone();
            tokio::spawn(async move {
                fp.transcribe(&audio, language.as_deref(), prompt.as_deref())
                    .await
            })
        });
        self.cmd
            .send(ReaderCmd::Commit(hint, Some(req.utterance.speech_ms), job))
            .map_err(|_| SttError::Closed)?;
        // The next utterance does not continue this audio: start the filter clean.
        self.upsampler.reset();
        send_event(&mut self.writer, &ClientEvent::Commit).await?;
        // Prompt for the NEXT utterance, sent only once this buffer is committed: a
        // session.update while audio is still buffered can re-run the in-flight item and
        // drop words the live partials already showed.
        self.refresh_prompt().await
    }

    async fn discard(&mut self) -> Result<(), SttError> {
        self.check_alive()?;
        self.upsampler.reset();
        send_event(&mut self.writer, &ClientEvent::Clear).await
    }

    async fn close(mut self: Box<Self>) {
        let _ = self.cmd.send(ReaderCmd::Shutdown);
        // Grace: the reader's own per-event timeout bounds a stuck commit.
        let wait = self.event_timeout + Duration::from_secs(1);
        if tokio::time::timeout(wait, &mut self.reader).await.is_err() {
            self.reader.abort();
        }
        let _ = self.writer.close().await;
    }
}

/// A committed turn whose live segments wait for its final re-transcription.
struct HeldTurn {
    job: Option<FinalJob>,
    segments: Vec<SttSegment>,
}

/// What the reader hands the ordered emitter.
enum Emit {
    /// Sent as is, in order.
    Event(SttEvent),
    /// A finished turn: its final text (if accepted) or its live segments, then `UtteranceDone`.
    Turn(HeldTurn, bool),
}

/// How long the emitter waits on a final re-transcription beyond the client's own timeout.
const FINAL_WAIT: Duration = Duration::from_secs(10);

#[allow(clippy::too_many_arguments)]
async fn read_loop(
    mut rd: SplitStream<WsStream>,
    mut cmd_rx: mpsc::UnboundedReceiver<ReaderCmd>,
    sink: mpsc::Sender<SttEvent>,
    mut turns: TurnMachine,
    event_timeout: Duration,
    dead: Arc<AtomicBool>,
    context: Arc<Mutex<RollingContext>>,
    final_pass: bool,
) {
    let (emit_tx, emit_rx) = mpsc::unbounded_channel();
    let emitter = tokio::spawn(emit_loop(
        emit_rx,
        sink.clone(),
        dead.clone(),
        context.clone(),
    ));
    read_events(
        &mut rd,
        &mut cmd_rx,
        &sink,
        &mut turns,
        event_timeout,
        &dead,
        &context,
        final_pass,
        &emit_tx,
    )
    .await;
    drop(emit_tx);
    let _ = emitter.await;
}

#[allow(clippy::too_many_arguments)]
async fn read_events(
    rd: &mut SplitStream<WsStream>,
    cmd_rx: &mut mpsc::UnboundedReceiver<ReaderCmd>,
    sink: &mpsc::Sender<SttEvent>,
    turns: &mut TurnMachine,
    event_timeout: Duration,
    dead: &Arc<AtomicBool>,
    context: &Arc<Mutex<RollingContext>>,
    final_pass: bool,
    emit: &mpsc::UnboundedSender<Emit>,
) {
    let mut shutting_down = false;
    let mut cmd_open = true;
    // Turns in commit order; segments go to the oldest one not done. Segments arriving before
    // any commit (early sentences of the turn being spoken) wait in `open`.
    let mut held: VecDeque<HeldTurn> = VecDeque::new();
    let mut open: Vec<SttSegment> = Vec::new();
    loop {
        let waiting = turns.outstanding() > 0;
        if shutting_down && !waiting {
            break;
        }
        let outs = tokio::select! {
            cmd = cmd_rx.recv(), if cmd_open => {
                match cmd {
                    Some(ReaderCmd::Commit(hint, speech_ms, job)) => {
                        turns.expect_commit_with(hint, speech_ms);
                        if final_pass {
                            held.push_back(HeldTurn { job, segments: std::mem::take(&mut open) });
                        } else if let Some(j) = job {
                            j.abort();
                        }
                    }
                    Some(ReaderCmd::Shutdown) => shutting_down = true,
                    None => { cmd_open = false; shutting_down = true; }
                }
                Vec::new()
            }
            msg = next_message(rd, waiting.then_some(event_timeout)) => match msg {
                Next::Event(ev) => turns.on_event(ev),
                Next::Ignored => Vec::new(),
                Next::Closed => { dead.store(true, Ordering::Relaxed); turns.fail_all() }
                Next::TimedOut => {
                    warn!("realtime transcription timed out waiting for events");
                    dead.store(true, Ordering::Relaxed);
                    turns.fail_all()
                }
            },
        };
        let lost = dead.load(Ordering::Relaxed);
        if !outs.is_empty() {
            let langs = turns.meeting_languages();
            context
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set_languages(langs);
        }
        for out in outs {
            match out {
                Out::Segment {
                    text,
                    lang,
                    confidence,
                    is_early,
                } => {
                    let seg = SttSegment::new(text, lang, confidence, is_early);
                    if !final_pass {
                        let _ = emit.send(Emit::Event(SttEvent::Segment(seg)));
                    } else if let Some(t) = held.front_mut() {
                        t.segments.push(seg);
                    } else {
                        open.push(seg);
                    }
                }
                Out::Partial { text } => {
                    // Live text is display only and never waits behind a final pass.
                    if sink.send(SttEvent::Partial { text }).await.is_err() {
                        debug!("stt sink closed; stopping reader");
                        dead.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                Out::Done { ok } => {
                    let ev = match held.pop_front() {
                        Some(t) if final_pass => Emit::Turn(t, ok),
                        _ => Emit::Event(SttEvent::UtteranceDone { ok }),
                    };
                    let _ = emit.send(ev);
                }
            }
        }
        if lost || dead.load(Ordering::Relaxed) {
            return;
        }
    }
}

/// Sends the reader's output in order, swapping each held turn's live segments for its final
/// re-transcription when that is accepted.
async fn emit_loop(
    mut rx: mpsc::UnboundedReceiver<Emit>,
    sink: mpsc::Sender<SttEvent>,
    dead: Arc<AtomicBool>,
    context: Arc<Mutex<RollingContext>>,
) {
    while let Some(item) = rx.recv().await {
        let events = match item {
            Emit::Event(ev) => vec![ev],
            Emit::Turn(turn, ok) => {
                let recent = context
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .snapshot(Instant::now());
                let mut evs: Vec<SttEvent> = resolve_turn(turn, &recent)
                    .await
                    .into_iter()
                    .map(SttEvent::Segment)
                    .collect();
                evs.push(SttEvent::UtteranceDone { ok });
                evs
            }
        };
        for ev in events {
            if let SttEvent::Segment(seg) = &ev {
                context
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(&seg.text, Instant::now());
            }
            if sink.send(ev).await.is_err() {
                debug!("stt sink closed; stopping emitter");
                dead.store(true, Ordering::Relaxed);
                return;
            }
        }
    }
}

/// The segments a held turn ends with: its final text as one segment when the live model heard
/// something and the final looks sane, else the live segments unchanged.
async fn resolve_turn(turn: HeldTurn, recent: &str) -> Vec<SttSegment> {
    let HeldTurn { job, segments } = turn;
    let Some(job) = job else {
        return segments;
    };
    if segments.is_empty() {
        // The live model heard nothing usable (or the guard dropped it): keep it dropped.
        job.abort();
        return segments;
    }
    let heard: Vec<String> = segments.iter().map(|s| s.text.clone()).collect();
    let lang = segments
        .iter()
        .max_by_key(|s| s.text.chars().count())
        .map(|s| s.lang.clone())
        .unwrap_or_default();
    // The live model is prompted with the transcript so far and, on a turn it cannot make out,
    // sometimes returns a piece of it: that is not new speech.
    let kept: Vec<SttSegment> = segments
        .into_iter()
        .filter(|s| !echoes(&s.text, recent))
        .collect();
    let live: Vec<String> = if kept.is_empty() {
        heard.clone()
    } else {
        kept.iter().map(|s| s.text.clone()).collect()
    };
    let final_text = match tokio::time::timeout(FINAL_WAIT, job).await {
        Ok(Ok(t)) => t,
        _ => None,
    };
    match final_text {
        Some(text) if accept(&text, &live) && !echoes(&text, recent) => {
            debug!(live = %heard.join(" "), r#final = %text, "stt final re-transcription used");
            vec![SttSegment::new(text, lang, None, false)]
        }
        other => {
            debug!(live = %heard.join(" "), r#final = ?other, kept = kept.len(), "stt final re-transcription not used");
            kept
        }
    }
}

enum Next {
    Event(ServerEvent),
    Ignored,
    Closed,
    TimedOut,
}

async fn next_message(rd: &mut SplitStream<WsStream>, timeout: Option<Duration>) -> Next {
    let fut = rd.next();
    let item = match timeout {
        Some(t) => match tokio::time::timeout(t, fut).await {
            Ok(i) => i,
            Err(_) => return Next::TimedOut,
        },
        None => fut.await,
    };
    match item {
        None | Some(Err(_)) | Some(Ok(Message::Close(_))) => Next::Closed,
        Some(Ok(Message::Text(t))) => match serde_json::from_str::<ServerEvent>(&t) {
            Ok(ev) => Next::Event(ev),
            Err(e) => {
                debug!(error = %e, "unparseable realtime event ignored");
                Next::Ignored
            }
        },
        Some(Ok(_)) => Next::Ignored,
    }
}
