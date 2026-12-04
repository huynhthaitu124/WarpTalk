//! Hallucination guard for final transcripts.
//!
//! Whisper-family models invent text when the committed audio holds little speech (a breath, a
//! click, room noise, a cut-off word): short stock replies in a language the speaker never
//! declared ("Yeah.", "How?"), or a fluent sentence far longer than the audio. Without token
//! logprobs (next-gen models do not return them) these are caught from what the pipeline knows
//! independently of the model: how long the endpointer heard speech and which language the
//! speaker declared.
//!
//! Rules (all derived, no phrase lists):
//! - **Speaking rate**: people say at most ~7 syllables per second. A transcript needing more
//!   syllables than the measured speech allows cannot have come from that audio.
//! - **Off-language filler**: a very short transcript (≤ [`FILLER_MAX_WORDS`] words) from a
//!   short turn, in a script/language other than the declared one, is the model's prior talking,
//!   not the speaker (real code-switching comes inside longer sentences).

use crate::turns::guess_language;

/// Upper bound of the speaking rate (syllables per second of detected speech).
const MAX_SYLLABLES_PER_S: f32 = 7.0;
/// Syllables allowed on top of the rate (endpointer trims onsets; one word may straddle).
const RATE_SLACK_SYLLABLES: f32 = 2.0;
/// Transcripts up to this many words count as filler for the language check.
pub const FILLER_MAX_WORDS: usize = 2;
/// Turns shorter than this (ms of speech) are where filler hallucinations happen.
const FILLER_MAX_SPEECH_MS: u32 = 1_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    TooLongForAudio,
    OffLanguageFiller,
    /// Two unrelated scripts in one short turn ("それ kiểu sách", "| 특"): a decoder that
    /// switched language mid-noise, never real speech.
    MixedScripts,
    /// The prompt's code-switch seed read back as if it had been said (prompt echo on noise).
    PromptEcho,
    /// A short non-Latin line ("います") from a speaker pinned to a Latin-script language: the
    /// decoder ignoring the pin on noise or foreign speech, never what was said.
    WrongScript,
    /// The decoder looping ("the the the the", "ok ok ok ok ok ok ok ok"): one word run four
    /// times in a row, or a long line made of a handful of words.
    Repetition,
    /// The model itself was unsure (low mean token logprob): a short turn read from noise
    /// ("Hallo.", "A fovala.") or a long one it guessed through.
    LowConfidence,
}

/// Same word this many times in a row is a decoder loop.
const LOOP_RUN: usize = 4;
/// Lines of at least this many words are checked for low word variety.
const VARIETY_MIN_WORDS: usize = 8;
/// Below this share of distinct words a long line is a loop.
const MIN_WORD_VARIETY: f32 = 0.3;
/// Turns of at most this many words count as short for [`low_confidence`].
const SHORT_TURN_WORDS: usize = 3;
/// Mean token logprob floor of short turns: they carry little context, so an invented one is
/// the commonest error and costs the least to drop.
const SHORT_MIN_AVG_LOGPROB: f32 = -0.7;
/// Mean token logprob floor of longer turns (only guesses through noise sink this low).
const MIN_AVG_LOGPROB: f32 = -1.2;

/// Non-Latin lines up to this many letters count as stray fragments for [`wrong_script`];
/// longer ones may be real foreign speech and stay (the client can then offer a language).
const WRONG_SCRIPT_MAX_LETTERS: usize = 8;

/// Declared languages written in a non-Latin script.
fn non_latin_language(code: &str) -> bool {
    matches!(
        code,
        "ja" | "ko" | "zh" | "th" | "ru" | "uk" | "ar" | "fa" | "he" | "hi" | "bn" | "ta" | "el"
    )
}

/// See [`Rejection::WrongScript`].
pub(crate) fn wrong_script(text: &str, declared: Option<&str>) -> bool {
    let Some(decl) = declared.map(base).filter(|d| !d.is_empty() && d != "auto") else {
        return false;
    };
    if non_latin_language(&decl) {
        return false;
    }
    let scripts: Vec<&str> = text.chars().filter_map(script).collect();
    !scripts.is_empty()
        && scripts.len() <= WRONG_SCRIPT_MAX_LETTERS
        && scripts.iter().all(|s| *s != "latin")
}

/// Checks a final transcript against the turn it came from. `speech_ms == None` (unknown)
/// skips the duration-based rules.
pub fn check(text: &str, speech_ms: Option<u32>, declared: Option<&str>) -> Result<(), Rejection> {
    check_with(text, speech_ms, declared, &[])
}

/// [`check`] that also knows the language this speaker has been heard speaking in longer turns
/// (`heard`: the meeting's languages so far). With no declared language (auto-detect) a short turn
/// must be in English, one of the meeting's languages, or a script we cannot tell apart; anything else is the model guessing a
/// language for noise ("ค่ะ", "특").
/// Lower-case words without punctuation, for comparing a transcript with a seed.
fn seed_words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Six or more consecutive words of a code-switch seed: the model repeating its prompt. Real
/// speech sharing a phrase or two with the seed ("check log đi") stays.
fn echoes_seed(text: &str) -> bool {
    const MIN_RUN: usize = 6;
    let t = seed_words(text);
    if t.len() < MIN_RUN {
        return false;
    }
    crate::context::CODE_SWITCH_SEEDS.iter().any(|seed| {
        let s = seed_words(seed);
        t.windows(MIN_RUN)
            .any(|w| s.windows(MIN_RUN).any(|x| x == w))
    })
}

pub fn check_with(
    text: &str,
    speech_ms: Option<u32>,
    declared: Option<&str>,
    heard: &[String],
) -> Result<(), Rejection> {
    if mixed_scripts(text) {
        return Err(Rejection::MixedScripts);
    }
    if echoes_seed(text) {
        return Err(Rejection::PromptEcho);
    }
    if wrong_script(text, declared) {
        return Err(Rejection::WrongScript);
    }
    if repeats(text) {
        return Err(Rejection::Repetition);
    }
    let Some(ms) = speech_ms else { return Ok(()) };
    let syllables = syllables(text) as f32;
    let allowed = RATE_SLACK_SYLLABLES + MAX_SYLLABLES_PER_S * ms as f32 / 1000.0;
    if syllables > allowed {
        return Err(Rejection::TooLongForAudio);
    }
    if let Some(decl) = declared.map(base).filter(|d| !d.is_empty() && d != "auto")
        && ms < FILLER_MAX_SPEECH_MS
        && words(text) <= FILLER_MAX_WORDS
    {
        let got = guess_language(text);
        if got != "und" && got != decl && !compatible(&decl, got) {
            return Err(Rejection::OffLanguageFiller);
        }
    }
    let auto = declared
        .map(base)
        .is_none_or(|d| d.is_empty() || d == "auto");
    if auto && ms < FILLER_MAX_SPEECH_MS && words(text) <= FILLER_MAX_WORDS {
        let got = guess_language(text);
        let known = got == "und" || got == "en" || heard.iter().any(|h| base(h) == got);
        if !known {
            return Err(Rejection::OffLanguageFiller);
        }
    }
    Ok(())
}

/// A decoder loop: one word [`LOOP_RUN`] times in a row, or a line of [`VARIETY_MIN_WORDS`]+
/// words with under [`MIN_WORD_VARIETY`] distinct ones.
pub(crate) fn repeats(text: &str) -> bool {
    let ws: Vec<String> = text
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let looped = ws
        .windows(LOOP_RUN)
        .any(|win| win.iter().all(|w| *w == win[0]));
    if looped {
        return true;
    }
    if ws.len() < VARIETY_MIN_WORDS {
        return false;
    }
    let distinct = ws.iter().collect::<std::collections::HashSet<_>>().len();
    (distinct as f32) < MIN_WORD_VARIETY * ws.len() as f32
}

/// The model's own confidence in `text` is too low to show it. `None` (no logprobs) never
/// rejects.
pub fn low_confidence(text: &str, avg_logprob: Option<f32>) -> bool {
    let Some(lp) = avg_logprob else { return false };
    let floor = if words(text) <= SHORT_TURN_WORDS {
        SHORT_MIN_AVG_LOGPROB
    } else {
        MIN_AVG_LOGPROB
    };
    lp < floor
}

/// Script family of a letter (`None` for punctuation, digits and symbols).
fn script(c: char) -> Option<&'static str> {
    match c {
        '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{9FFF}' => Some("cjk"),
        '\u{AC00}'..='\u{D7AF}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' => {
            Some("hangul")
        }
        '\u{0E00}'..='\u{0E7F}' => Some("thai"),
        '\u{0400}'..='\u{04FF}' => Some("cyrillic"),
        '\u{0600}'..='\u{06FF}' => Some("arabic"),
        '\u{0900}'..='\u{097F}' => Some("devanagari"),
        c if c.is_alphabetic() && (c < '\u{0250}' || ('\u{1E00}'..='\u{1EFF}').contains(&c)) => {
            Some("latin")
        }
        _ => None,
    }
}

pub(crate) fn mixed_scripts(text: &str) -> bool {
    let mut first: Option<&str> = None;
    for s in text.chars().filter_map(script) {
        match first {
            None => first = Some(s),
            Some(f) if f != s => return true,
            _ => {}
        }
    }
    false
}

fn base(code: &str) -> String {
    code.split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// `guess_language` only tells scripts apart: Latin text without Vietnamese marks reads "en",
/// so it cannot contradict another Latin-script language that lacks distinctive letters.
fn compatible(declared: &str, guessed: &str) -> bool {
    guessed == "en" && !matches!(declared, "vi" | "ja" | "ko" | "zh" | "th" | "ru" | "ar")
}

fn words(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .count()
}

/// Syllable estimate: CJK/kana/hangul characters count one each; a Vietnamese word is one
/// syllable; other words count their vowel groups (at least one).
fn syllables(text: &str) -> usize {
    let mut total = 0;
    for w in text.split_whitespace() {
        let cjk = w.chars().filter(|c| is_cjk(*c)).count();
        if cjk > 0 {
            total += cjk;
            continue;
        }
        if !w.chars().any(char::is_alphabetic) {
            // Numbers are read aloud: count digits generously as one syllable each, capped.
            total += w.chars().filter(char::is_ascii_digit).count().min(4);
            continue;
        }
        if guess_language(w) == "vi" {
            total += 1;
            continue;
        }
        let mut groups = 0;
        let mut in_vowel = false;
        for c in w.chars().flat_map(char::to_lowercase) {
            let v = matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
            if v && !in_vowel {
                groups += 1;
            }
            in_vowel = v;
        }
        // Silent final "e" ("make", "time").
        if groups > 1
            && w.to_lowercase()
                .trim_end_matches(|c: char| !c.is_alphabetic())
                .ends_with('e')
        {
            groups -= 1;
        }
        total += groups.max(1);
    }
    total
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7AF}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_language_filler_in_short_turns_is_rejected() {
        assert_eq!(
            check("Yeah.", Some(500), Some("vi")),
            Err(Rejection::OffLanguageFiller)
        );
        assert_eq!(
            check("How?", Some(700), Some("vi-VN")),
            Err(Rejection::OffLanguageFiller)
        );
        // Same words from an English speaker are fine.
        assert_eq!(check("Yeah.", Some(500), Some("en")), Ok(()));
        // A Vietnamese speaker's short Vietnamese reply is fine.
        assert_eq!(check("Chưa.", Some(400), Some("vi")), Ok(()));
    }

    #[test]
    fn decoder_loops_are_rejected() {
        assert_eq!(
            check("the the the the", None, None),
            Err(Rejection::Repetition)
        );
        assert_eq!(
            check("ok ok, ok. ok yes ok ok ok ok ok", None, None),
            Err(Rejection::Repetition)
        );
        // Real repetition people do say stays.
        assert_eq!(check("no no no, wait", None, None), Ok(()));
        assert_eq!(
            check(
                "we need to test it and test it again before the release",
                None,
                None
            ),
            Ok(())
        );
    }

    #[test]
    fn unsure_short_turns_are_dropped_and_long_ones_get_more_room() {
        assert!(low_confidence("Hallo.", Some(-0.9)));
        assert!(low_confidence("A fovala.", Some(-1.4)));
        assert!(!low_confidence("Yes.", Some(-0.2)));
        assert!(!low_confidence("Hallo.", None));
        let long = "so the second item on the agenda is the budget review";
        assert!(!low_confidence(long, Some(-0.9)));
        assert!(low_confidence(long, Some(-1.5)));
    }

    #[test]
    fn mixed_scripts_are_rejected() {
        assert_eq!(
            check("それ kiểu sách", Some(1_200), None),
            Err(Rejection::MixedScripts)
        );
        assert_eq!(
            check("| 특", Some(400), Some("en")),
            Err(Rejection::WrongScript)
        );
        assert_eq!(
            check("東京 Tokyo", Some(1_200), Some("ja")),
            Err(Rejection::MixedScripts)
        );
        assert_eq!(check("Xin chào, OK nhé", Some(1_500), None), Ok(()));
        assert_eq!(check("Hello world", Some(1_000), Some("en")), Ok(()));
    }

    #[test]
    fn short_non_latin_lines_from_a_latin_pin_are_dropped() {
        assert_eq!(
            check("います", Some(2_000), Some("vi")),
            Err(Rejection::WrongScript)
        );
        assert_eq!(
            check("ありがとう", Some(3_000), Some("en")),
            Err(Rejection::WrongScript)
        );
        // Long foreign text may be real speech; pins to non-Latin languages and auto are untouched.
        assert_eq!(
            check(
                "今日は会議の資料を確認してから連絡します",
                Some(4_000),
                Some("vi")
            ),
            Ok(())
        );
        assert_eq!(check("はい", Some(2_000), Some("ja")), Ok(()));
        assert!(!wrong_script("います", None));
        assert!(!wrong_script("Ừ", Some("vi")));
    }

    #[test]
    fn auto_mode_drops_short_turns_in_unheard_languages() {
        assert_eq!(
            check("ค่ะ", Some(500), None),
            Err(Rejection::OffLanguageFiller)
        );
        assert_eq!(
            check("특", Some(400), Some("auto")),
            Err(Rejection::OffLanguageFiller)
        );
        assert_eq!(check("Yeah.", Some(500), None), Ok(()));
        assert_eq!(check_with("はい", Some(500), None, &["ja".into()]), Ok(()));
        assert_eq!(
            check_with("Dạ.", Some(400), Some("auto"), &["vi".into(), "en".into()]),
            Ok(())
        );
        assert_eq!(check("สวัสดีครับ ยินดีที่ได้รู้จัก วันนี้", Some(2_500), None), Ok(()));
    }

    #[test]
    fn code_switching_inside_longer_speech_is_kept() {
        assert_eq!(check("deploy xong rồi", Some(900), Some("vi")), Ok(()));
        assert_eq!(check("OK, deploy it now", Some(2_000), Some("vi")), Ok(()));
    }

    #[test]
    fn text_longer_than_the_audio_is_rejected() {
        let invented = "Cảm ơn các bạn đã theo dõi và hẹn gặp lại các bạn trong video tiếp theo";
        assert_eq!(
            check(invented, Some(600), Some("vi")),
            Err(Rejection::TooLongForAudio)
        );
        assert_eq!(check(invented, Some(3_000), Some("vi")), Ok(()));
        assert_eq!(
            check(
                "Thank you very much for watching this video",
                Some(500),
                Some("en")
            ),
            Err(Rejection::TooLongForAudio)
        );
    }

    #[test]
    fn fast_real_speech_passes() {
        // ~5.5 syllables/s: fast but human.
        assert_eq!(
            check("cái của em nó chạy rồi nè", Some(1_100), Some("vi")),
            Ok(())
        );
        assert_eq!(
            check("Anh xem đi nhiều nhà đẹp lắm.", Some(1_200), Some("vi")),
            Ok(())
        );
    }

    #[test]
    fn unknown_duration_or_language_skips_rules() {
        assert_eq!(check("Yeah.", None, Some("vi")), Ok(()));
        assert_eq!(check("Yeah.", Some(300), None), Ok(()));
        assert_eq!(check("Yeah.", Some(300), Some("auto")), Ok(()));
    }

    #[test]
    fn syllable_estimate() {
        assert_eq!(syllables("hello world"), 3);
        assert_eq!(syllables("make time"), 2);
        assert_eq!(syllables("tiếng Việt"), 2);
        assert_eq!(syllables("会議です"), 4);
    }

    #[test]
    fn prompt_seed_echo_is_dropped_but_shared_phrases_stay() {
        let seed = crate::context::CODE_SWITCH_SEEDS[0];
        assert_eq!(
            check(seed, Some(8_000), Some("vi")),
            Err(Rejection::PromptEcho)
        );
        assert_eq!(
            check("Mình join meeting rồi, anh check log", None, Some("vi")),
            Err(Rejection::PromptEcho)
        );
        assert!(
            check(
                "Tôi join meeting rồi, check log đi.",
                Some(2_500),
                Some("vi")
            )
            .is_ok()
        );
    }
}
