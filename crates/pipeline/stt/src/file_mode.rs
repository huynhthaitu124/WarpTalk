//! Pseudo-live STT on the file transcription endpoint only (`STT_MODE=file`, experimental).
//!
//! No realtime socket. While the speaker talks, the turn's audio so far (its last
//! [`PARTIAL_WINDOW_S`] seconds) is re-transcribed on a growing window, at 1, 2, 4 and 8 s of turn
//! audio and then every [`PARTIAL_MAX_STEP_S`] (the first words show early, a long turn is not
//! resent every second), and shown as the live partial. Words two consecutive partials agree on
//! are locked ([`PartialLock`]): later partials only change the words after them, so the live
//! text stops flickering. At commit the gated utterance is transcribed whole; that text is the
//! turn's only segment. Costs ~2x one file pass per minute of speech (well under the realtime
//! model) and adds the file request's latency (~1-2 s) to every final.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use warptalk_pipeline_runtime::{
    CommitRequest, SessionParams, SpeechToText, SttError, SttEvent, SttSegment, SttSession,
};

use crate::config::{OpenAiSttConfig, base_language};
use crate::final_pass::{FinalPass, Transcript, hallucinated};
use crate::guard;
use crate::lang::{LangDetectConfig, relabel};
use crate::turns::guess_language;

const RATE: usize = 16_000;
/// Turn audio (seconds) at which the first partial is requested.
pub const PARTIAL_FIRST_S: f32 = 1.0;
/// Longest step (seconds of new audio) between two partials once the window has doubled up to it.
pub const PARTIAL_MAX_STEP_S: f32 = 4.0;
/// Partials re-transcribe at most this much of the turn's tail, so a long turn does not resend
/// a growing buffer every few seconds.
pub const PARTIAL_WINDOW_S: usize = 20;
/// File model used when `final_model` is not set.
pub const DEFAULT_FILE_MODEL: &str = "gpt-4o-mini-transcribe";
/// Tail of the previous turn (seconds) prepended to a turn that starts right after it (a cap
/// split or a VAD cut mid-sentence): the file model drops words clipped at an audio edge, so the
/// words at the cut are transcribed again here and the repeat is trimmed against the previous text.
pub const OVERLAP_S: f32 = 1.5;
/// A turn starting within this much of the previous turn's last speech counts as a cut.
const BACK_TO_BACK: Duration = Duration::from_millis(600);
/// A turn at least this long establishes the speaker's language (same as the realtime path).
const ESTABLISH_MIN_SPEECH_MS: u32 = 1_500;
/// Speech the endpointer misses on fast or overlapped speech (clipped onsets, short pauses it
/// counts as silence): added to the measured speech for the guard's speaking-rate budget.
const VAD_MARGIN_MS: u32 = 600;

/// Speech time the guard may assume for a turn: the measured speech, a margin for what the
/// endpointer misses, and the prepended tail of the previous turn when there is one, never more
/// than the audio actually sent. The whole sent audio is not the budget: it includes silence
/// padding (a 0.3 s cough can arrive in 2.5 s of audio), which would let invented sentences pass.
fn guard_budget_ms(speech_ms: u32, audio_ms: u32, tail_ms: u32) -> u32 {
    let budget = speech_ms
        .saturating_add(VAD_MARGIN_MS)
        .saturating_add(tail_ms);
    budget.min(audio_ms.max(speech_ms))
}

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
            next_partial: first_partial_at(),
            prev_tail: Vec::new(),
            prev_end: None,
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
    /// Prefix lock of this turn's partials.
    lock: PartialLock,
}

/// Turn length (samples) at which the first partial is requested.
fn first_partial_at() -> usize {
    (PARTIAL_FIRST_S * RATE as f32) as usize
}

/// Turn length (samples) for the next partial after one sent at `len` samples: the window doubles
/// (1, 2, 4, 8 s) until a step reaches [`PARTIAL_MAX_STEP_S`], then grows by that step.
fn next_partial_at(len: usize) -> usize {
    let max_step = (PARTIAL_MAX_STEP_S * RATE as f32) as usize;
    len + len.clamp(first_partial_at(), max_step)
}

/// Word compared without case and punctuation.
fn word_key(w: &str) -> String {
    w.chars()
        .filter(|c| c.is_alphanumeric() || *c == '\'')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Locks the words of a turn's live text that two consecutive partials agree on (the
/// LocalAgreement-2 rule of streaming Whisper): a locked word is shown as first written, later
/// partials only change the words after the locked prefix.
#[derive(Debug, Default)]
struct PartialLock {
    /// Words agreed by two consecutive partials, as shown.
    locked: Vec<String>,
    /// Words of the previous partial.
    prev: Vec<String>,
}

/// How far a new partial may drift (in words) from the locked prefix's length when it is
/// realigned on the last locked word.
const LOCK_REALIGN_WORDS: usize = 3;

impl PartialLock {
    /// Live text to show for a new partial `text`.
    fn apply(&mut self, text: &str) -> String {
        let new: Vec<String> = text.split_whitespace().map(str::to_string).collect();
        let keys: Vec<String> = new.iter().map(|w| word_key(w)).collect();
        // Extend the lock with what this partial and the previous one agree on.
        let agreed = self
            .prev
            .iter()
            .zip(&keys)
            .take_while(|(p, k)| !k.is_empty() && word_key(p) == **k)
            .count();
        let n = self.locked.len();
        let follows_lock = keys.len() >= n
            && self
                .locked
                .iter()
                .zip(&keys)
                .all(|(l, k)| word_key(l) == *k);
        if follows_lock && agreed > n {
            self.locked.extend_from_slice(&new[n..agreed]);
        }
        self.prev = new.clone();
        let n = self.locked.len();
        // Words after the locked prefix: aligned on the last locked word when this partial reads
        // the prefix differently, else by position.
        let tail_from = if follows_lock || n == 0 {
            n
        } else {
            let last = word_key(&self.locked[n - 1]);
            let lo = n.saturating_sub(1 + LOCK_REALIGN_WORDS);
            let hi = (n + LOCK_REALIGN_WORDS).min(keys.len());
            (lo..hi)
                .rev()
                .find(|&i| keys[i] == last)
                .map_or(n.min(keys.len()), |i| i + 1)
        };
        let mut shown = self.locked.clone();
        shown.extend_from_slice(&new[tail_from.min(new.len())..]);
        shown.join(" ")
    }
}

struct Job {
    turn: u64,
    text: JoinHandle<Option<Transcript>>,
    hint: Option<String>,
    speech_ms: u32,
    /// Length of the audio sent, previous turn's tail and silence padding included: the cap of
    /// the guard's budget (see [`guard_budget_ms`]).
    audio_ms: u32,
    /// Length of the previous turn's tail prepended to this turn's audio (0 when not overlapped).
    tail_ms: u32,
    /// The audio starts with the previous turn's tail: trim words repeating its text.
    overlapped: bool,
}

struct FileSession {
    pass: Arc<FinalPass>,
    lang: Option<String>,
    sink: mpsc::Sender<SttEvent>,
    /// Audio fed for the current turn.
    buf: Vec<f32>,
    /// Turn length (samples) at which the next partial is requested.
    next_partial: usize,
    /// Last [`OVERLAP_S`] of the previous committed turn's audio.
    prev_tail: Vec<f32>,
    /// When the previous committed turn's speech ended.
    prev_end: Option<Instant>,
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
        self.next_partial = first_partial_at();
        self.turn.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn maybe_partial(&mut self) {
        if self.buf.len() < self.next_partial || self.partial_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        self.next_partial = next_partial_at(self.buf.len());
        let start = self.buf.len().saturating_sub(PARTIAL_WINDOW_S * RATE);
        // A window that no longer starts at the turn's start shifts every word: relock.
        let slid = start > 0;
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
            let scored = pass
                .transcribe_scored(&audio, language.as_deref(), None, true)
                .await;
            busy.store(false, Ordering::SeqCst);
            // A short early window is where the model guesses most: drop unsure partials.
            let Some(text) = scored
                .filter(|t| !guard::low_confidence(&t.text, t.avg_logprob))
                .map(|t| t.text)
                .filter(|t| partial_ok(t, language.as_deref()))
            else {
                return;
            };
            if turn.load(Ordering::SeqCst) != id {
                return;
            }
            let text = {
                let Ok(mut l) = latest.lock() else {
                    return;
                };
                if l.turn != id || slid {
                    l.turn = id;
                    l.lock = PartialLock::default();
                }
                let text = l.lock.apply(&text);
                l.text = text.clone();
                text
            };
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
        self.maybe_partial();
        Ok(())
    }

    async fn commit(&mut self, req: CommitRequest) -> Result<(), SttError> {
        let turn = self.turn.load(Ordering::SeqCst);
        let hint = req.utterance.lang.clone().or_else(|| self.lang.clone());
        let language = self.language(hint.as_deref());
        let pass = self.pass.clone();
        // A gated chunk that already showed live text is committed without audio: use what was
        // streamed for this turn.
        let mut audio: Vec<f32> = if req.utterance.audio.is_empty() {
            std::mem::take(&mut self.buf)
        } else {
            req.utterance.audio.to_vec()
        };
        let stamps = &req.utterance.stamps;
        let overlapped = !self.prev_tail.is_empty()
            && !audio.is_empty()
            && self.prev_end.is_some_and(|end| {
                stamps.audio_arrived.saturating_duration_since(end) < BACK_TO_BACK
            });
        let tail_len = ((OVERLAP_S * RATE as f32) as usize).min(audio.len());
        let tail = audio[audio.len() - tail_len..].to_vec();
        let tail_ms = if overlapped {
            (self.prev_tail.len() as u64 * 1000 / RATE as u64) as u32
        } else {
            0
        };
        if overlapped {
            let mut joined = std::mem::take(&mut self.prev_tail);
            joined.extend_from_slice(&audio);
            audio = joined;
        }
        self.prev_tail = tail;
        self.prev_end = stamps.speech_end.or(Some(stamps.audio_arrived));
        let speech_ms = req.utterance.speech_ms;
        let samples = audio.len();
        let text = tokio::spawn(async move {
            let text = pass
                .transcribe_scored(&audio, language.as_deref(), None, true)
                .await;
            if text.is_none() {
                warn!(
                    samples,
                    speech_ms, "stt file mode: transcription returned no text"
                );
            }
            text
        });
        self.jobs
            .send(Job {
                turn,
                text,
                hint,
                speech_ms,
                audio_ms: (samples as u64 * 1000 / RATE as u64) as u32,
                tail_ms,
                overlapped,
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
    // Last text the model returned, kept even when the turn was rejected or dropped, so the next
    // turn's overlapped tail is still trimmed (one rejection must not cascade into the next).
    let mut last_raw: Option<String> = None;
    while let Some(job) = rx.recv().await {
        let text = match tokio::time::timeout(wait, job.text).await {
            Ok(Ok(t)) => t,
            Ok(Err(_)) => None,
            Err(_) => {
                warn!(turn = job.turn, "stt file mode: transcription timed out");
                None
            }
        };
        // The request failed or timed out: the last partial of this turn is better than nothing.
        let (text, avg_logprob) = match text {
            Some(t) => (Some(t.text), t.avg_logprob),
            None => (
                latest
                    .lock()
                    .ok()
                    .filter(|l| l.turn == job.turn && !l.text.is_empty())
                    .map(|l| l.text.clone()),
                None,
            ),
        };
        if text.is_none() {
            warn!(
                turn = job.turn,
                speech_ms = job.speech_ms,
                "stt file mode: turn lost (no final, no partial)"
            );
        }
        // Drop the words the previous turn's tail repeated.
        let prev = std::mem::replace(&mut last_raw, text.clone());
        let text = match (text, job.overlapped, prev) {
            (Some(t), true, Some(prev)) => {
                let trimmed = trim_overlap(&prev, &t);
                (!trimmed.is_empty()).then_some(trimmed)
            }
            (t, _, _) => t,
        };
        let segment = text.and_then(|t| {
            labeller.segment(
                &t,
                job.hint.as_deref(),
                job.speech_ms,
                guard_budget_ms(job.speech_ms, job.audio_ms, job.tail_ms),
                avg_logprob,
            )
        });
        let segment = segment.filter(|(t, _)| {
            // The file model sometimes returns the previous turn again (audio padding overlap).
            let repeat = recent.iter().any(|r| r == t);
            if repeat {
                info!(text = %t, "stt file mode: repeated turn dropped");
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

/// Most words compared when trimming an overlap.
const OVERLAP_MAX_WORDS: usize = 10;
/// Leading words of the new text skipped while looking for the overlap: the tail can start
/// mid-word, which the model transcribes as a stray word.
const OVERLAP_SKIP_WORDS: usize = 2;

/// `text` without its leading words that repeat the end of `prev` (the overlapped tail). Words
/// compare lower-case without punctuation; stray leading words before the match are dropped too.
/// No match: `text` unchanged.
fn trim_overlap(prev: &str, text: &str) -> String {
    let key = |w: &str| {
        w.chars()
            .filter(|c| c.is_alphanumeric() || *c == '\'')
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let p: Vec<String> = prev
        .split_whitespace()
        .map(key)
        .filter(|w| !w.is_empty())
        .collect();
    let raw: Vec<&str> = text.split_whitespace().collect();
    let t: Vec<String> = raw.iter().map(|w| key(w)).collect();
    for k in (1..=OVERLAP_MAX_WORDS.min(p.len()).min(t.len())).rev() {
        let end = &p[p.len() - k..];
        for skip in 0..=OVERLAP_SKIP_WORDS {
            if skip + k > t.len() {
                break;
            }
            // A lone common word is too weak a match to skip words for.
            if k == 1 && (skip > 0 || end[0].chars().count() < 4) {
                continue;
            }
            if t[skip..skip + k] == *end {
                return raw[skip + k..].join(" ");
            }
        }
    }
    text.to_string()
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
        budget_ms: u32,
        avg_logprob: Option<f32>,
    ) -> Option<(String, String)> {
        let hint = hint
            .map(base_language)
            .filter(|h| !h.is_empty() && h != "auto");
        let candidates = self.candidates();
        if let Err(why) = guard::check_with(text, Some(budget_ms), hint.as_deref(), &candidates) {
            info!(
                text,
                ?why,
                speech_ms,
                budget_ms,
                "stt file mode: turn rejected"
            );
            return None;
        }
        if hallucinated(text) {
            info!(text, "stt file mode: invented phrase dropped");
            return None;
        }
        if guard::low_confidence(text, avg_logprob) {
            info!(
                text,
                ?avg_logprob,
                speech_ms,
                "stt file mode: unsure turn dropped"
            );
            return None;
        }
        debug!(text, ?avg_logprob, speech_ms, "stt file mode: turn kept");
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

    /// Turns from a production log (speech_ms as measured; audio padded to >= 2.5 s) that the
    /// speech-only budget rejected as TooLongForAudio although they were real speech.
    #[test]
    fn guard_budget_keeps_fast_real_speech() {
        let cases = [
            // (text, speech_ms, audio_ms, tail_ms)
            (
                "but it's certainly not a silver bullet, and we're treating it as another tool, a",
                2_656,
                4_500,
                0,
            ),
            (
                "another tool, another layer in our agent's environment.",
                1_184,
                3_500,
                1_500,
            ),
            (
                "is property-based testing as well for UIs, so we use this library called Bombadil",
                1_568,
                4_000,
                1_500,
            ),
            (
                "custom virtualization library and we use them there to check them out.",
                1_792,
                4_000,
                1_500,
            ),
            (
                "Xong rồi anh lấy đá xuống xong rồi anh mới đổ đi.",
                992,
                2_600,
                0,
            ),
        ];
        for (text, speech, audio, tail) in cases {
            let budget = guard_budget_ms(speech, audio, tail);
            assert_eq!(guard::check(text, Some(budget), None), Ok(()), "{text}");
        }
    }

    /// Silence padding must not widen the budget: a short noise turn sent in 2.5 s of audio
    /// still rejects a fluent invented sentence.
    #[test]
    fn guard_budget_ignores_silence_padding() {
        assert_eq!(guard_budget_ms(320, 2_528, 0), 920);
        assert_eq!(guard_budget_ms(2_000, 2_100, 0), 2_100);
        assert_eq!(guard_budget_ms(1_000, 0, 0), 1_000);
        let budget = guard_budget_ms(500, 2_500, 0);
        assert_eq!(
            guard::check(
                "Thank you very much for watching this video",
                Some(budget),
                Some("en")
            ),
            Err(guard::Rejection::TooLongForAudio)
        );
        let invented = "Cảm ơn các bạn đã theo dõi và hẹn gặp lại các bạn trong video tiếp theo";
        let budget = guard_budget_ms(600, 2_600, 0);
        assert_eq!(
            guard::check(invented, Some(budget), Some("vi")),
            Err(guard::Rejection::TooLongForAudio)
        );
    }

    #[test]
    fn labeller_uses_hint_and_guess() {
        let mut l = Labeller::new(vec![]);
        let (_, lang) = l
            .segment("Xin chào mọi người hôm nay", None, 2_000, 2_000, None)
            .unwrap();
        assert_eq!(lang, "vi");
        let (_, lang) = l
            .segment(
                "Today we talk about agents",
                Some("en-US"),
                2_000,
                2_000,
                None,
            )
            .unwrap();
        assert_eq!(lang, "en");
    }

    #[test]
    fn labeller_drops_noise() {
        let mut l = Labeller::new(vec!["en".into()]);
        assert!(
            l.segment("Thanks for watching!", None, 3_000, 3_000, None)
                .is_none()
        );
        assert!(l.segment("それ kiểu sách", None, 800, 800, None).is_none());
        // Far more text than the audio could hold.
        let long = "word ".repeat(60);
        assert!(
            l.segment(long.trim(), Some("en"), 1_000, 1_000, None)
                .is_none()
        );
        // The model was unsure of a short line read from noise.
        assert!(l.segment("Hallo.", None, 600, 600, Some(-1.1)).is_none());
        assert!(
            l.segment("Okay.", Some("en"), 600, 600, Some(-0.1))
                .is_some()
        );
    }

    #[test]
    fn trims_repeated_tail_words() {
        // The model re-heard the clipped words at the cut: keep only what is new.
        assert_eq!(
            trim_overlap(
                "people like Bret Taylor, who famously...",
                "who famously rewrote all of Google Maps in a weekend."
            ),
            "rewrote all of Google Maps in a weekend."
        );
        // A stray partial word before the match is dropped too.
        assert_eq!(
            trim_overlap(
                "how to maintain or",
                "Ning maintain or even improve the quality"
            ),
            "even improve the quality"
        );
        // No overlap: unchanged; a lone short word never counts.
        assert_eq!(
            trim_overlap("we shipped it", "Then the team grew"),
            "Then the team grew"
        );
        assert_eq!(trim_overlap("this is it", "it works"), "it works");
        // Everything repeated: nothing left.
        assert_eq!(trim_overlap("keep it simple", "keep it simple."), "");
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
            lock: PartialLock::default(),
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
            Some(Transcript {
                text: "first turn text here".to_string(),
                avg_logprob: Some(-0.2),
            })
        });
        let failed = tokio::spawn(async { None });
        let job = |turn, text| Job {
            turn,
            text,
            hint: Some("en".into()),
            speech_ms: 3_000,
            audio_ms: 3_000,
            tail_ms: 0,
            overlapped: false,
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

    #[test]
    fn partial_window_doubles_then_steps() {
        let s = |sec: f32| (sec * RATE as f32) as usize;
        assert_eq!(first_partial_at(), s(1.0));
        assert_eq!(next_partial_at(s(1.0)), s(2.0));
        assert_eq!(next_partial_at(s(2.0)), s(4.0));
        assert_eq!(next_partial_at(s(4.0)), s(8.0));
        assert_eq!(next_partial_at(s(8.0)), s(12.0));
        // A partial sent late (audio kept coming while one was in flight) still steps from there.
        assert_eq!(next_partial_at(s(1.3)), s(2.6));
    }

    #[test]
    fn partial_lock_grows_on_agreement() {
        let mut lock = PartialLock::default();
        assert_eq!(lock.apply("hello there"), "hello there");
        assert!(lock.locked.is_empty());
        // Second partial agrees on "hello there": both words lock, as this partial wrote them.
        assert_eq!(lock.apply("Hello there, how are"), "Hello there, how are");
        assert_eq!(lock.locked, vec!["Hello", "there,"]);
        assert_eq!(
            lock.apply("hello there how are you"),
            "Hello there, how are you"
        );
        assert_eq!(lock.locked, vec!["Hello", "there,", "how", "are"]);
    }

    #[test]
    fn partial_lock_keeps_locked_words_when_reread_differently() {
        let mut lock = PartialLock::default();
        lock.apply("we ship the build");
        lock.apply("we ship the build today");
        assert_eq!(lock.locked, vec!["we", "ship", "the", "build"]);
        // The model rereads the start differently: locked words stay, the tail is realigned on
        // the last locked word.
        assert_eq!(
            lock.apply("we shipped a build today at noon"),
            "we ship the build today at noon"
        );
        assert_eq!(lock.locked, vec!["we", "ship", "the", "build"]);
        // No anchor found: the tail starts at the locked length.
        assert_eq!(
            lock.apply("totally other words here and more"),
            "we ship the build and more"
        );
    }

    #[test]
    fn partial_lock_handles_shorter_partial() {
        let mut lock = PartialLock::default();
        lock.apply("one two three");
        lock.apply("one two three four");
        assert_eq!(lock.apply("one two"), "one two three");
        assert_eq!(lock.locked, vec!["one", "two", "three"]);
    }
}
