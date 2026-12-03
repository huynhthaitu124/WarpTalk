//! Pseudo-live STT on the file transcription endpoint only (`STT_MODE=file`, experimental).
//!
//! No realtime socket. While the speaker talks, the turn's audio so far (its last
//! [`PARTIAL_WINDOW_S`] seconds) is re-transcribed every [`PARTIAL_EVERY_S`] seconds of new audio
//! and shown as the live partial. At commit the gated utterance is transcribed whole; that text
//! is the turn's only segment. Costs ~3x one file pass per minute of speech (still well under the
//! realtime model) and adds the file request's latency (~1-2 s) to every final.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info};
use warptalk_pipeline_runtime::{
    CommitRequest, SessionParams, SpeechToText, SttError, SttEvent, SttSegment, SttSession,
};

use crate::config::{OpenAiSttConfig, base_language};
use crate::final_pass::{FinalPass, hallucinated};
use crate::guard;
use crate::lang::{LangDetectConfig, relabel};
use crate::turns::guess_language;

const RATE: usize = 16_000;
/// New audio (seconds) between two partial requests.
pub const PARTIAL_EVERY_S: f32 = 2.5;
/// Partials re-transcribe at most this much of the turn's tail, so a long turn does not resend
/// a growing buffer every few seconds.
pub const PARTIAL_WINDOW_S: usize = 20;
/// File model used when `final_model` is not set.
pub const DEFAULT_FILE_MODEL: &str = "gpt-4o-mini-transcribe";
/// A turn at least this long establishes the speaker's language (same as the realtime path).
const ESTABLISH_MIN_SPEECH_MS: u32 = 1_500;

/// [`SpeechToText`] over the file transcription endpoint (see the module docs).
#[derive(Debug, Clone)]
pub struct OpenAiFileStt {
    pass: Arc<FinalPass>,
    language_hint: Option<String>,
    final_wait: Duration,
}

impl OpenAiFileStt {
    /// `None` without an API key. The model is `final_model`, else [`DEFAULT_FILE_MODEL`].
    pub fn new(cfg: &OpenAiSttConfig) -> Option<Self> {
        let mut cfg = cfg.clone();
        if cfg
            .final_model
            .as_deref()
            .is_none_or(|m| m.trim().is_empty())
        {
            cfg.final_model = Some(DEFAULT_FILE_MODEL.into());
        }
        let pass = FinalPass::from_config(&cfg)?;
        info!(model = pass.model(), "stt file mode (pseudo-live) on");
        Some(Self {
            pass: Arc::new(pass),
            language_hint: cfg.language_hint.clone(),
            final_wait: Duration::from_millis(cfg.final_timeout_ms + 2_000),
        })
    }
}

#[async_trait]
impl SpeechToText for OpenAiFileStt {
    async fn open_session(
        &self,
        params: SessionParams,
        sink: mpsc::Sender<SttEvent>,
    ) -> Result<Box<dyn SttSession>, SttError> {
        let lang = params.lang_hint.or_else(|| self.language_hint.clone());
        let mut declared: Vec<String> = Vec::new();
        for l in &params.languages {
            let b = base_language(l);
            if !b.is_empty() && b != "auto" && !declared.contains(&b) {
                declared.push(b);
            }
        }
        let latest = Arc::new(Mutex::new(Latest::default()));
        let (jobs, rx) = mpsc::unbounded_channel();
        let emitter = tokio::spawn(emit_loop(
            rx,
            sink.clone(),
            Labeller::new(declared),
            latest.clone(),
            self.final_wait,
        ));
        Ok(Box::new(FileSession {
            pass: self.pass.clone(),
            lang,
            sink,
            buf: Vec::new(),
            since_partial: 0,
            turn: Arc::new(AtomicU64::new(0)),
            partial_busy: Arc::new(AtomicBool::new(false)),
            latest,
            jobs,
            emitter,
        }))
    }
}

/// Last partial shown, per turn: the fallback text when the turn's final request fails.
#[derive(Debug, Default)]
struct Latest {
    turn: u64,
    text: String,
}

struct Job {
    turn: u64,
    text: JoinHandle<Option<String>>,
    hint: Option<String>,
    speech_ms: u32,
}

struct FileSession {
    pass: Arc<FinalPass>,
    lang: Option<String>,
    sink: mpsc::Sender<SttEvent>,
    /// Audio fed for the current turn.
    buf: Vec<f32>,
    /// Samples fed since the last partial request.
    since_partial: usize,
    /// Current turn; bumped at commit / discard so late partials of an old turn are dropped.
    turn: Arc<AtomicU64>,
    partial_busy: Arc<AtomicBool>,
    latest: Arc<Mutex<Latest>>,
    jobs: mpsc::UnboundedSender<Job>,
    emitter: JoinHandle<()>,
}

impl FileSession {
    fn language(&self, hint: Option<&str>) -> Option<String> {
        hint.or(self.lang.as_deref())
            .map(base_language)
            .filter(|l| !l.is_empty() && l != "auto")
    }

    fn next_turn(&mut self) -> u64 {
        self.buf.clear();
        self.since_partial = 0;
        self.turn.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn maybe_partial(&mut self) {
        if (self.since_partial as f32) < PARTIAL_EVERY_S * RATE as f32
            || self.partial_busy.swap(true, Ordering::SeqCst)
        {
            return;
        }
        self.since_partial = 0;
        let start = self.buf.len().saturating_sub(PARTIAL_WINDOW_S * RATE);
        let audio = self.buf[start..].to_vec();
        let (pass, sink, busy, turn, latest) = (
            self.pass.clone(),
            self.sink.clone(),
            self.partial_busy.clone(),
            self.turn.clone(),
            self.latest.clone(),
        );
        let id = turn.load(Ordering::SeqCst);
        let language = self.language(None);
        tokio::spawn(async move {
            let text = pass.transcribe(&audio, language.as_deref(), None).await;
            busy.store(false, Ordering::SeqCst);
            let Some(text) = text.filter(|t| partial_ok(t, language.as_deref())) else {
                return;
            };
            if turn.load(Ordering::SeqCst) != id {
                return;
            }
            if let Ok(mut l) = latest.lock() {
                *l = Latest {
                    turn: id,
                    text: text.clone(),
                };
            }
            let _ = sink.send(SttEvent::Partial { text }).await;
        });
    }
}

/// A partial worth showing: not noise read as another script or a known invention.
fn partial_ok(text: &str, declared: Option<&str>) -> bool {
    !guard::mixed_scripts(text) && !guard::wrong_script(text, declared) && !hallucinated(text)
}

#[async_trait]
impl SttSession for FileSession {
    async fn feed(&mut self, pcm_16k: &[f32]) -> Result<(), SttError> {
        if self.jobs.is_closed() {
            return Err(SttError::Closed);
        }
        self.buf.extend_from_slice(pcm_16k);
        self.since_partial += pcm_16k.len();
        self.maybe_partial();
        Ok(())
    }

    async fn commit(&mut self, req: CommitRequest) -> Result<(), SttError> {
        let turn = self.turn.load(Ordering::SeqCst);
        let hint = req.utterance.lang.clone().or_else(|| self.lang.clone());
        let language = self.language(hint.as_deref());
        let pass = self.pass.clone();
        let audio = req.utterance.audio.clone();
        let text =
            tokio::spawn(async move { pass.transcribe(&audio, language.as_deref(), None).await });
        self.jobs
            .send(Job {
                turn,
                text,
                hint,
                speech_ms: req.utterance.speech_ms,
            })
            .map_err(|_| SttError::Closed)?;
        self.next_turn();
        Ok(())
    }

    async fn discard(&mut self) -> Result<(), SttError> {
        self.next_turn();
        Ok(())
    }

    async fn close(self: Box<Self>) {
        let this = *self;
        drop(this.jobs);
        let _ = tokio::time::timeout(Duration::from_secs(15), this.emitter).await;
    }
}

/// Emits each committed turn's segment and `UtteranceDone`, in commit order.
async fn emit_loop(
    mut rx: mpsc::UnboundedReceiver<Job>,
    sink: mpsc::Sender<SttEvent>,
    mut labeller: Labeller,
    latest: Arc<Mutex<Latest>>,
    wait: Duration,
) {
    let mut recent: VecDeque<String> = VecDeque::new();
    while let Some(job) = rx.recv().await {
        let text = match tokio::time::timeout(wait, job.text).await {
            Ok(Ok(t)) => t,
            _ => None,
        };
        // The request failed or timed out: the last partial of this turn is better than nothing.
        let text = text.or_else(|| {
            latest
                .lock()
                .ok()
                .filter(|l| l.turn == job.turn && !l.text.is_empty())
                .map(|l| l.text.clone())
        });
        let segment = text.and_then(|t| labeller.segment(&t, job.hint.as_deref(), job.speech_ms));
        let segment = segment.filter(|(t, _)| {
            // The file model sometimes returns the previous turn again (audio padding overlap).
            let repeat = recent.iter().any(|r| r == t);
            if repeat {
                debug!(text = %t, "stt file mode: repeated turn dropped");
            }
            !repeat
        });
        if let Some((text, lang)) = segment {
            recent.push_back(text.clone());
            if recent.len() > 3 {
                recent.pop_front();
            }
            if sink
                .send(SttEvent::Segment(SttSegment::new(text, lang, None, false)))
                .await
                .is_err()
            {
                return;
            }
        }
        if sink
            .send(SttEvent::UtteranceDone { ok: true })
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Labels a turn's language and guards it, like the realtime path does.
struct Labeller {
    declared: Vec<String>,
    /// Speech ms heard per language (turns of [`ESTABLISH_MIN_SPEECH_MS`] or more).
    heard: HashMap<String, u32>,
}

impl Labeller {
    fn new(declared: Vec<String>) -> Self {
        Self {
            declared,
            heard: HashMap::new(),
        }
    }

    fn candidates(&self) -> Vec<String> {
        let mut v: Vec<String> = self.heard.keys().cloned().collect();
        for d in &self.declared {
            if !v.contains(d) {
                v.push(d.clone());
            }
        }
        v
    }

    /// `(text, lang)`, or `None` when the text looks like noise.
    fn segment(
        &mut self,
        text: &str,
        hint: Option<&str>,
        speech_ms: u32,
    ) -> Option<(String, String)> {
        let hint = hint
            .map(base_language)
            .filter(|h| !h.is_empty() && h != "auto");
        let candidates = self.candidates();
        if let Err(why) = guard::check_with(text, Some(speech_ms), hint.as_deref(), &candidates) {
            debug!(text, ?why, "stt file mode: turn rejected");
            return None;
        }
        if hallucinated(text) {
            debug!(text, "stt file mode: invented phrase dropped");
            return None;
        }
        let label = hint.unwrap_or_else(|| guess_language(text).to_string());
        let lang = relabel(text, &label, &candidates, &LangDetectConfig::default())
            .map_or(label, str::to_owned);
        if speech_ms >= ESTABLISH_MIN_SPEECH_MS && lang != "und" {
            *self.heard.entry(lang.clone()).or_default() += speech_ms;
        }
        Some((text.to_string(), lang))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn labeller_uses_hint_and_guess() {
        let mut l = Labeller::new(vec![]);
        let (_, lang) = l
            .segment("Xin chào mọi người hôm nay", None, 2_000)
            .unwrap();
        assert_eq!(lang, "vi");
        let (_, lang) = l
            .segment("Today we talk about agents", Some("en-US"), 2_000)
            .unwrap();
        assert_eq!(lang, "en");
    }

    #[test]
    fn labeller_drops_noise() {
        let mut l = Labeller::new(vec!["en".into()]);
        assert!(l.segment("Thanks for watching!", None, 3_000).is_none());
        assert!(l.segment("それ kiểu sách", None, 800).is_none());
        // Far more text than the audio could hold.
        let long = "word ".repeat(60);
        assert!(l.segment(long.trim(), Some("en"), 1_000).is_none());
    }

    #[test]
    fn partial_filter() {
        assert!(partial_ok(
            "We built an agent that works on code",
            Some("en")
        ));
        assert!(!partial_ok("Subtitles by the Amara.org community", None));
    }

    #[tokio::test]
    async fn emits_in_commit_order_with_partial_fallback() {
        let (tx, mut out) = mpsc::channel(16);
        let (jobs, rx) = mpsc::unbounded_channel();
        let latest = Arc::new(Mutex::new(Latest {
            turn: 1,
            text: "fallback words from the partial".into(),
        }));
        let emitter = tokio::spawn(emit_loop(
            rx,
            tx,
            Labeller::new(vec![]),
            latest,
            Duration::from_secs(2),
        ));
        let slow = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Some("first turn text here".to_string())
        });
        let failed = tokio::spawn(async { None });
        let job = |turn, text| Job {
            turn,
            text,
            hint: Some("en".into()),
            speech_ms: 3_000,
        };
        jobs.send(job(0, slow)).unwrap();
        jobs.send(job(1, failed)).unwrap();
        drop(jobs);
        emitter.await.unwrap();
        let mut got = Vec::new();
        while let Ok(ev) = out.try_recv() {
            got.push(match ev {
                SttEvent::Segment(s) => s.text,
                SttEvent::UtteranceDone { .. } => "|".into(),
                SttEvent::Partial { text } => format!("~{text}"),
            });
        }
        assert_eq!(
            got,
            [
                "first turn text here",
                "|",
                "fallback words from the partial",
                "|"
            ]
        );
    }
}
