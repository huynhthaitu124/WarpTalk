//! Final re-transcription of each turn.
//!
//! The live model (`gpt-live-transcribe`) transcribes audio as it is appended, which is what makes
//! the live partials possible, but on short turns with little context it mishears a lot (a talk
//! where "I'm Lena Potato, I work on …" came out as "I'm writing potato works on …"). The same
//! audio sent whole to the file transcription endpoint (`gpt-4o-transcribe`) comes back nearly
//! word for word. So the live session keeps driving the partials, and once a turn is committed
//! its audio is transcribed again here; that text becomes the turn's segment (what is translated,
//! saved and shown), unless it looks wrong, in which case the live segments are kept.

use std::time::Duration;

use std::sync::atomic::{AtomicBool, Ordering};

use tracing::{debug, warn};

use crate::config::OpenAiSttConfig;
use crate::turns::clean_text;

/// Turns shorter than this are not worth a request (the endpoint rejects < 0.1 s anyway).
const MIN_SAMPLES: usize = 16_000 * 3 / 10;
/// Phrases the file models invent on noise or music; a final carrying one the live text did not
/// hear is not trusted.
const HALLUCINATIONS: &[&str] = &[
    "thank you for watching",
    "thanks for watching",
    "subtitles by",
    "subscribe",
    "amara.org",
    "cảm ơn các bạn đã theo dõi",
    "hãy đăng ký kênh",
    "ご視聴ありがとうございました",
];

/// Client of the file transcription endpoint used for the final pass.
pub struct FinalPass {
    client: reqwest::Client,
    url: String,
    api_key: String,
    model: String,
    /// Token logprobs are still requested (cleared when the model rejects the selector).
    logprobs: AtomicBool,
}

impl std::fmt::Debug for FinalPass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FinalPass")
            .field("url", &self.url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl FinalPass {
    /// `None` when the final pass is switched off (`final_model` empty) or no key is set.
    pub fn from_config(cfg: &OpenAiSttConfig) -> Option<Self> {
        let model = cfg.final_model.as_deref()?.trim();
        if model.is_empty() || cfg.api_key.is_empty() {
            return None;
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(cfg.final_timeout_ms))
            .build()
            .ok()?;
        Some(Self {
            client,
            url: cfg.final_url.clone(),
            api_key: cfg.api_key.clone(),
            logprobs: AtomicBool::new(model.starts_with("gpt-4o")),
            model: model.to_string(),
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Transcribes one turn (16 kHz mono). `None` on any failure: the caller keeps the live text.
    pub async fn transcribe(
        &self,
        pcm_16k: &[f32],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> Option<String> {
        self.transcribe_scored(pcm_16k, language, prompt, false)
            .await
            .map(|t| t.text)
    }

    /// Like [`Self::transcribe`], with the average token logprob when `scored` and the model
    /// returns them (`gpt-4o*-transcribe`). A model that rejects the selector is retried once
    /// without it and never asked again.
    pub async fn transcribe_scored(
        &self,
        pcm_16k: &[f32],
        language: Option<&str>,
        prompt: Option<&str>,
        scored: bool,
    ) -> Option<Transcript> {
        if pcm_16k.len() < MIN_SAMPLES {
            return None;
        }
        let wav = wav_pcm16(pcm_16k);
        let mut fields: Vec<(&str, &str)> =
            vec![("model", self.model.as_str()), ("response_format", "json")];
        if let Some(l) = language.filter(|l| !l.is_empty() && *l != "auto") {
            fields.push(("language", l));
        }
        if let Some(p) = prompt.filter(|p| !p.trim().is_empty()) {
            fields.push(("prompt", p));
        }
        let with_logprobs = scored && self.logprobs.load(Ordering::Relaxed);
        if with_logprobs {
            let mut scored_fields = fields.clone();
            scored_fields.push(("include[]", "logprobs"));
            match self.request(&scored_fields, &wav).await {
                Ok(json) => return transcript(&json),
                Err(Some(status)) if status == reqwest::StatusCode::BAD_REQUEST => {
                    warn!(model = %self.model, "final transcription: logprobs rejected, turned off");
                    self.logprobs.store(false, Ordering::Relaxed);
                }
                Err(_) => return None,
            }
        }
        self.request(&fields, &wav)
            .await
            .ok()
            .and_then(|j| transcript(&j))
    }

    /// One request; `Err(Some(status))` when the endpoint answered with an error status.
    async fn request(
        &self,
        fields: &[(&str, &str)],
        wav: &[u8],
    ) -> Result<serde_json::Value, Option<reqwest::StatusCode>> {
        let boundary = format!("warptalk-{:016x}", wav.len() as u64 ^ 0x5bd1_e995);
        let body = multipart_body(&boundary, fields, wav);
        let res = self
            .client
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await;
        let res = match res {
            Ok(r) => r,
            Err(e) => {
                debug!(error = %e, "final transcription request failed");
                return Err(None);
            }
        };
        if !res.status().is_success() {
            debug!(status = %res.status(), "final transcription rejected");
            return Err(Some(res.status()));
        }
        res.json().await.map_err(|_| None)
    }
}

/// A transcription and how sure the model was of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub text: String,
    /// Mean token logprob; `None` when the model returned none.
    pub avg_logprob: Option<f32>,
}

/// Text and mean token logprob of a transcription response.
fn transcript(json: &serde_json::Value) -> Option<Transcript> {
    let text = json
        .get("text")
        .and_then(|t| t.as_str())
        .and_then(clean_text)?;
    let lps: Vec<f64> = json
        .get("logprobs")
        .and_then(|l| l.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.get("logprob").and_then(serde_json::Value::as_f64))
                .collect()
        })
        .unwrap_or_default();
    let avg_logprob =
        (!lps.is_empty()).then(|| (lps.iter().sum::<f64>() / lps.len() as f64) as f32);
    Some(Transcript { text, avg_logprob })
}

/// Whether the final text may replace the live segments of the turn.
pub fn accept(final_text: &str, live: &[String]) -> bool {
    let live_text = live.join(" ");
    let live_chars = live_text.chars().count();
    let final_chars = final_text.chars().count();
    if final_chars == 0 {
        return false;
    }
    // Far longer than what was heard live: the file model went on inventing.
    if final_chars > live_chars * 3 + 60 {
        return false;
    }
    // Far shorter: the file model skipped a clause the live text has (it does that on turns cut
    // mid-sentence); losing words is worse than a misheard one.
    let (live_words, final_words) = (words(&live_text).len(), words(final_text).len());
    if live_words >= 5 && final_words * 10 < live_words * 6 {
        return false;
    }
    // A different sentence altogether (the file model heard another part of the audio, or made
    // one up): a correction fixes a few misheard words, it keeps most of what was heard live.
    if live_words >= 4 && overlap(&live_text, final_text) < 4 {
        return false;
    }
    let lower = final_text.to_lowercase();
    let live_lower = live_text.to_lowercase();
    if HALLUCINATIONS
        .iter()
        .any(|h| lower.contains(h) && !live_lower.contains(h))
    {
        return false;
    }
    // A script the live text did not have (Japanese, Hebrew… on noise or music): keep the live one.
    let live_scripts = scripts(&live_text);
    scripts(final_text).iter().all(|s| live_scripts.contains(s))
}

/// Whether `text` carries a phrase the file models invent on noise or music.
pub fn hallucinated(text: &str) -> bool {
    let lower = text.to_lowercase();
    HALLUCINATIONS.iter().any(|h| lower.contains(h))
}

/// Whether `text` (3+ words) is a word-for-word piece of `recent`: a model returning part of its
/// prompt instead of transcribing.
pub fn echoes(text: &str, recent: &str) -> bool {
    let t = words(text);
    if t.len() < 3 {
        return false;
    }
    let r = words(recent);
    r.windows(t.len()).any(|w| w == t.as_slice())
}

/// Tenths (0..=10, rounded down) of the live words found in the final, comparing word stems (first 4 chars, so "work"/"works" and "codebase"/"code" match).
fn overlap(live: &str, final_text: &str) -> usize {
    let stem = |w: &String| w.chars().take(4).collect::<String>();
    let live: Vec<String> = words(live).iter().map(stem).collect();
    if live.is_empty() {
        return 10;
    }
    let fin: Vec<String> = words(final_text).iter().map(stem).collect();
    let hit = live.iter().filter(|w| fin.contains(w)).count();
    hit * 10 / live.len()
}

/// Lowercased words without punctuation.
fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric() || *c == '\'')
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// Coarse writing systems of a text: Latin (incl. Vietnamese) is 0, others by Unicode block.
fn scripts(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for c in text.chars().filter(|c| c.is_alphabetic()) {
        let cp = c as u32;
        let script = match cp {
            0..=0x024F | 0x1E00..=0x1EFF => 0,
            // Kana and CJK ideographs count as one (Japanese mixes them).
            0x3040..=0x30FF | 0x3400..=0x9FFF => 0x3000,
            _ => cp & !0x7F,
        };
        if !out.contains(&script) {
            out.push(script);
        }
    }
    out
}

/// 16 kHz mono f32 -> WAV (pcm16 little-endian).
pub fn wav_pcm16(pcm_16k: &[f32]) -> Vec<u8> {
    const RATE: u32 = 16_000;
    let data_len = (pcm_16k.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in warptalk_audio::f32_to_i16(pcm_16k) {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn multipart_body(boundary: &str, fields: &[(&str, &str)], wav: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(wav.len() + 512);
    for (name, value) in fields {
        b.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    b.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"turn.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    b.extend_from_slice(wav);
    b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    b
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn transcript_carries_the_mean_logprob() {
        let json = serde_json::json!({
            "text": " Hallo. ",
            "logprobs": [{"token": "Hal", "logprob": -1.0}, {"token": "lo.", "logprob": -0.5}]
        });
        let t = transcript(&json).unwrap();
        assert_eq!(t.text, "Hallo.");
        assert!((t.avg_logprob.unwrap() + 0.75).abs() < 1e-6);
        let plain = transcript(&serde_json::json!({"text": "Hi there"})).unwrap();
        assert_eq!(plain.avg_logprob, None);
    }

    #[test]
    fn accepts_a_corrected_turn() {
        let live = vec!["Again I'm writing potato works on Create short form.".to_string()];
        assert!(accept(
            "Alright, so again, I'm Lena Potato. I work on GAFA at SpaceX SSI.",
            &live
        ));
    }

    #[test]
    fn rejects_runaway_or_invented_text() {
        let live = vec!["Okay.".to_string()];
        assert!(!accept(&"word ".repeat(40), &live));
        assert!(!accept("Thank you for watching!", &["Yeah".to_string()]));
        assert!(!accept("", &live));
    }

    #[test]
    fn rejects_a_script_switch() {
        let live = vec!["Xin chào mọi người".to_string()];
        assert!(!accept("こんにちは皆さん", &live));
        assert!(accept("Xin chào mọi người.", &live));
        // Same script but a translation, not a transcription: nothing in common with the live text.
        assert!(!accept("Hello everyone.", &live));
        assert!(!accept("שוב.", &["Again.".to_string()]));
        assert!(!accept("加油", &["Go on".to_string()]));
        assert!(accept("お疲れ様です。", &["おつかれさまです".to_string()]));
    }

    #[test]
    fn rejects_a_final_that_drops_a_clause() {
        let live = vec![
            "And so the quality of the input really matters, and it just so happens that your codebase is one of the largest.".to_string(),
        ];
        assert!(!accept(
            "So the quality of the input really matters.",
            &live
        ));
        assert!(accept(
            "And so the quality of the input really matters, and it just so happens that your code base is one of the largest inputs.",
            &live
        ));
    }

    #[test]
    fn rejects_a_final_unrelated_to_the_live_text() {
        let live = vec![
            "Validation, both runtime and formal, are great tools to layer on to find bugs"
                .to_string(),
        ];
        assert!(!accept(
            "So whenever you are crafting your agent, think about a deterministic check here.",
            &live
        ));
        assert!(accept(
            "Validation, both runtime and formal, are great tools to layer on to find bugs.",
            &live
        ));
    }

    #[test]
    fn detects_an_echo_of_the_prompt() {
        let recent = "with a little bit of pose required judgement Let's start with the codebase.";
        assert!(echoes("a little bit of pose required", recent));
        assert!(echoes("With a little bit of pose, required.", recent));
        assert!(!echoes("a little bit of prose", "nothing like it here"));
        assert!(!echoes("Let's start", recent));
        assert!(!echoes("start with the garden", recent));
    }

    #[test]
    fn wav_header_is_well_formed() {
        let w = wav_pcm16(&[0.0; 160]);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..12], b"WAVE");
        assert_eq!(w.len(), 44 + 320);
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 320);
    }

    #[test]
    fn multipart_carries_fields_and_file() {
        let b = multipart_body("B", &[("model", "m")], b"WAV");
        let s = String::from_utf8_lossy(&b);
        assert!(s.contains("name=\"model\"\r\n\r\nm\r\n"));
        assert!(s.contains("filename=\"turn.wav\""));
        assert!(s.ends_with("WAV\r\n--B--\r\n"));
    }

    /// Live check against the real endpoint:
    /// `FINAL_PASS_WAV=<16 kHz mono s16 wav> OPENAI_API_KEY=… cargo test -p warptalk-stt live_final_pass -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "calls the OpenAI API"]
    async fn live_final_pass() {
        let (Ok(path), Ok(key)) = (
            std::env::var("FINAL_PASS_WAV"),
            std::env::var("OPENAI_API_KEY"),
        ) else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let pcm: Vec<f32> = bytes[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
            .collect();
        let fp = FinalPass::from_config(&OpenAiSttConfig::new(key)).unwrap();
        let mut ok = 0;
        // Turns from the dump's VAD events (`<t_ms>,,,end … total=<ms>`), else 5 s chunks.
        let turns: Vec<&[f32]> = match std::env::var("FINAL_PASS_CSV") {
            Ok(csv) => std::fs::read_to_string(csv)
                .unwrap()
                .lines()
                .filter(|l| l.contains(",end "))
                .filter_map(|l| {
                    let end: usize = l.split(',').next()?.parse().ok()?;
                    let total: usize = l.rsplit("total=").next()?.trim().parse().ok()?;
                    let (a, b) = ((end - total) * 16, (end * 16).min(pcm.len()));
                    (a < b).then(|| &pcm[a..b])
                })
                .collect(),
            Err(_) => pcm.chunks(16_000 * 5).collect(),
        };
        for (i, turn) in turns.into_iter().take(14).enumerate() {
            let t = std::time::Instant::now();
            let text = fp.transcribe(turn, None, None).await;
            println!("turn {i} ({} ms): {text:?}", t.elapsed().as_millis());
            ok += usize::from(text.is_some());
        }
        assert!(ok > 0);
    }
}
