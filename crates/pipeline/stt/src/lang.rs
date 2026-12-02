//! Vietnamese / English language detection for code-switched speech (copilot `auto` / `multi`
//! language modes). A deliberately small, dependency-free heuristic: Vietnamese is recognised
//! by its diacritics (and, for text written without them, by a short list of very frequent
//! function words), English by its function words. It decides per *segment*, never per word.
//!
//! The thresholds live in [`LangDetectConfig`] (deserializable) so they can be tuned without a
//! release; the defaults were chosen on short meeting sentences and are conservative: when the
//! evidence is thin the provider's own answer (or the first declared language) wins.

use serde::Deserialize;

/// Tunables of [`detect`] / [`resolve_language`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LangDetectConfig {
    /// A text is `Vi` when at least this share of the evidence points to Vietnamese ...
    pub vi_min_share: f32,
    /// ... and `En` when at most this share does. In between it is `Mixed`.
    pub en_max_share: f32,
    /// Evidence weight of an ASCII word that is in neither stop list (English technical terms
    /// are mostly such words, but so are a few Vietnamese words written without diacritics).
    pub unknown_ascii_weight: f32,
    /// Below this much total evidence the text is `Unknown`.
    pub min_evidence: f32,
    /// Mixed text needs at least this much evidence on each side to be called `Mixed`.
    pub mixed_min_side: f32,
}

impl Default for LangDetectConfig {
    fn default() -> Self {
        Self {
            vi_min_share: 0.65,
            en_max_share: 0.2,
            unknown_ascii_weight: 0.5,
            min_evidence: 1.5,
            mixed_min_side: 2.0,
        }
    }
}

/// Which side dominates a mixed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dominant {
    Vi,
    En,
}

/// Outcome of [`detect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detected {
    Vi,
    En,
    /// Both languages are clearly present (code-switching); `Dominant` is the larger side.
    Mixed(Dominant),
    Unknown,
}

impl Detected {
    /// The single language to store for the segment (`None` when `Unknown`).
    pub fn language(self) -> Option<&'static str> {
        match self {
            Detected::Vi | Detected::Mixed(Dominant::Vi) => Some("vi"),
            Detected::En | Detected::Mixed(Dominant::En) => Some("en"),
            Detected::Unknown => None,
        }
    }
}

/// Characters only Vietnamese uses (in a vi/en context): the modified base letters, the tone
/// marked vowels of Latin-1 and the precomposed block U+1EA0..U+1EF9, and any combining mark.
fn is_vi_marked(c: char) -> bool {
    matches!(
        c,
        'ă' | 'â'
            | 'đ'
            | 'ê'
            | 'ô'
            | 'ơ'
            | 'ư'
            | 'Ă'
            | 'Â'
            | 'Đ'
            | 'Ê'
            | 'Ô'
            | 'Ơ'
            | 'Ư'
            | 'à'
            | 'á'
            | 'ã'
            | 'è'
            | 'é'
            | 'ì'
            | 'í'
            | 'ò'
            | 'ó'
            | 'õ'
            | 'ù'
            | 'ú'
            | 'ý'
            | 'À'
            | 'Á'
            | 'Ã'
            | 'È'
            | 'É'
            | 'Ì'
            | 'Í'
            | 'Ò'
            | 'Ó'
            | 'Õ'
            | 'Ù'
            | 'Ú'
            | 'Ý'
            | '\u{0300}'..='\u{036F}'
            | '\u{1EA0}'..='\u{1EF9}'
    )
}

/// Frequent Vietnamese words that are plain ASCII (text without diacritics, or with them
/// stripped by an upstream step).
const VI_ASCII: &[&str] = &[
    "toi", "ta", "anh", "chi", "em", "ban", "minh", "la", "va", "cua", "cho", "khong", "co",
    "duoc", "nhung", "mot", "cac", "nay", "do", "nhu", "voi", "trong", "de", "se", "da", "dang",
    "rat", "roi", "thi", "ma", "nen", "vi", "neu", "can", "phai", "lam", "gi", "sao", "nao", "ai",
    "hay", "cung", "con", "nguoi", "ngay", "nam", "xin", "chao", "cam", "on", "vang", "oi",
];

/// Frequent English function words.
const EN_STOP: &[&str] = &[
    "the", "and", "is", "are", "was", "were", "be", "been", "to", "of", "in", "on", "at", "for",
    "with", "this", "that", "these", "those", "it", "its", "we", "you", "they", "he", "she", "i",
    "my", "our", "your", "their", "have", "has", "had", "do", "does", "did", "not", "but", "or",
    "if", "so", "will", "would", "can", "could", "should", "just", "about", "from", "by", "as",
    "an", "a", "what", "when", "where", "which", "who", "how", "there", "here", "let", "lets",
    "let's", "ok", "okay", "yes", "no", "yeah", "thanks", "please", "need", "want", "think",
    "going", "get", "make", "then", "also", "after", "before", "more", "all", "some", "any",
];

/// Frequent French words that are neither English nor Vietnamese function words: a line with
/// [`OTHER_LATIN_MIN`] of them is another Latin-script language, which the vi/en heuristic must
/// not call English (nor, by its accents, Vietnamese).
const FR_STOP: &[&str] = &[
    "les",
    "des",
    "du",
    "avec",
    "mes",
    "est",
    "je",
    "c'est",
    "une",
    "pour",
    "que",
    "qui",
    "dans",
    "cette",
    "ce",
    "pas",
    "sur",
    "aux",
    "donc",
    "mais",
    "nous",
    "vous",
    "ils",
    "elle",
    "comme",
    "très",
    "être",
    "sont",
    "avons",
    "leur",
    "ici",
    "alors",
    "voilà",
    "oui",
    "merci",
    "bonjour",
    "le",
    "et",
    "il",
    "j'ai",
    "c'était",
    "parce",
    "aussi",
    "encore",
    "toujours",
    "évidemment",
];
/// See [`FR_STOP`].
const OTHER_LATIN_MIN: usize = 2;

/// The line reads as another Latin-script language (French), not vi/en.
pub fn other_latin(text: &str) -> bool {
    words(text)
        .filter(|w| FR_STOP.contains(&w.as_str()))
        .take(OTHER_LATIN_MIN)
        .count()
        >= OTHER_LATIN_MIN
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !(c.is_alphabetic() || c == '\'' || is_vi_marked(c)))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
}

/// Classify one segment's text.
pub fn detect(text: &str, cfg: &LangDetectConfig) -> Detected {
    let (mut vi, mut en) = (0.0f32, 0.0f32);
    for w in words(text) {
        if w.chars().any(is_vi_marked) {
            vi += 1.0;
        } else if EN_STOP.contains(&w.as_str()) {
            // "do" / "an" etc. are in both lists conceptually; English wins only when the word
            // is not also a very frequent Vietnamese one.
            if VI_ASCII.contains(&w.as_str()) {
                vi += 0.5;
                en += 0.5;
            } else {
                en += 1.0;
            }
        } else if VI_ASCII.contains(&w.as_str()) {
            vi += 1.0;
        } else if w.is_ascii() && w.len() >= 3 && w.bytes().all(|b| b.is_ascii_alphabetic()) {
            en += cfg.unknown_ascii_weight;
        }
    }
    let total = vi + en;
    if total < cfg.min_evidence {
        return Detected::Unknown;
    }
    let share = vi / total;
    if share >= cfg.vi_min_share {
        return Detected::Vi;
    }
    if share <= cfg.en_max_share {
        return Detected::En;
    }
    let dominant = if share >= 0.5 {
        Dominant::Vi
    } else {
        Dominant::En
    };
    if vi >= cfg.mixed_min_side && en >= cfg.mixed_min_side {
        Detected::Mixed(dominant)
    } else {
        match dominant {
            Dominant::Vi => Detected::Vi,
            Dominant::En => Detected::En,
        }
    }
}

fn base(lang: &str) -> String {
    lang.split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Language to store on a segment.
///
/// * `provider`: what the STT reported. With a hint it is just the hint echoed back, so it is
///   weak evidence; `auto`, `und`, empty mean "unknown".
/// * `allowed`: the session's declared languages (base codes, first = primary); empty = any.
/// * `conservative`: `true` (mode `auto`, a hint was sent) overrides an in-list provider
///   language only on strong evidence (`Vi` / `En`, not `Mixed`); `false` (mode `multi`, no
///   hint) takes any confident detection, mixed text going to its dominant side.
///
/// Languages other than `vi`/`en` are never produced by the heuristic: for them the
/// provider's answer is returned unchanged.
pub fn resolve_language(
    text: &str,
    provider: Option<&str>,
    allowed: &[String],
    conservative: bool,
    cfg: &LangDetectConfig,
) -> String {
    let prov = provider
        .map(base)
        .filter(|p| !p.is_empty() && p != "auto" && p != "und" && p != "unknown");
    let in_allowed = |l: &str| allowed.is_empty() || allowed.iter().any(|a| base(a) == l);
    if let Some(p) = &prov
        && p != "vi"
        && p != "en"
        && in_allowed(p)
    {
        return p.clone();
    }
    let detected = detect(text, cfg);
    let pick = match (detected, conservative) {
        (Detected::Mixed(_), true) => None,
        (d, _) => d.language(),
    };
    match pick {
        Some(l) if in_allowed(l) => l.to_owned(),
        _ => prov
            .or_else(|| allowed.first().map(|a| base(a)))
            .unwrap_or_else(|| "und".to_owned()),
    }
}

/// Shortest line (words) whose text may overrule a declared or script-guessed label: one or
/// two words ("OK", "Hi anh") are said in every language of a vi/en meeting and prove nothing.
pub const RELABEL_MIN_WORDS: usize = 3;
/// Least evidence (see [`detect`]) for a relabel.
const RELABEL_MIN_EVIDENCE: f32 = 2.0;

/// The language a line's *text* is written in when it clearly contradicts `label` (the
/// speaker's declared language, or the script guess); `None` keeps `label`.
///
/// Only vi <-> en, and only when the meeting has both (`candidates`: declared + heard, base
/// codes), so it never proposes a language nobody here speaks. Code-switched text (`Mixed`) and
/// short lines keep their label. Fixes the two failures of label-by-declaration: plain English
/// from a speaker declared `vi` (the Meet side of a bridge room) labelled `vi` and so never
/// translated for Vietnamese readers, and Vietnamese from a speaker declared `en`.
pub fn relabel(
    text: &str,
    label: &str,
    candidates: &[String],
    cfg: &LangDetectConfig,
) -> Option<&'static str> {
    let label = base(label);
    if label != "vi" && label != "en" {
        return None;
    }
    let has = |l: &str| candidates.iter().any(|c| base(c) == l);
    if !(has("vi") && has("en")) || words(text).count() < RELABEL_MIN_WORDS || other_latin(text) {
        return None;
    }
    let strict = LangDetectConfig {
        min_evidence: cfg.min_evidence.max(RELABEL_MIN_EVIDENCE),
        ..cfg.clone()
    };
    let found = match detect(text, &strict) {
        Detected::Vi => "vi",
        Detected::En => "en",
        Detected::Mixed(_) | Detected::Unknown => return None,
    };
    (found != label).then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> LangDetectConfig {
        LangDetectConfig::default()
    }

    fn vi_en() -> Vec<String> {
        vec!["vi".into(), "en".into()]
    }

    #[test]
    fn vietnamese_with_diacritics() {
        assert_eq!(
            detect("Chúng ta cần hoàn thành báo cáo trước thứ sáu", &cfg()),
            Detected::Vi
        );
    }

    #[test]
    fn vietnamese_without_diacritics() {
        assert_eq!(
            detect("toi khong biet anh co the lam duoc khong", &cfg()),
            Detected::Vi
        );
    }

    #[test]
    fn english() {
        assert_eq!(
            detect("Let's review the roadmap and then we can ship it", &cfg()),
            Detected::En
        );
    }

    #[test]
    fn code_switched_vietnamese_with_english_terms_stays_vietnamese() {
        let d = detect("Chúng ta cần deploy lên production vào chiều nay", &cfg());
        assert_eq!(d.language(), Some("vi"));
    }

    #[test]
    fn genuinely_mixed_is_reported_mixed_with_a_dominant_side() {
        let d = detect(
            "Ok let's sync on the roadmap, sau đó chúng ta release bản mới",
            &cfg(),
        );
        assert!(matches!(d, Detected::Mixed(_)), "{d:?}");
        assert!(d.language().is_some());
    }

    #[test]
    fn numbers_and_symbols_are_unknown() {
        assert_eq!(detect("12:30 - 4.5%", &cfg()), Detected::Unknown);
        assert_eq!(detect("", &cfg()), Detected::Unknown);
    }

    #[test]
    fn resolve_auto_keeps_the_hint_unless_the_evidence_is_strong() {
        // The hint echoed back on clearly English text is overridden ...
        let l = resolve_language(
            "let's review the roadmap",
            Some("vi"),
            &vi_en(),
            true,
            &cfg(),
        );
        assert_eq!(l, "en");
        // ... but not on thin evidence, or on genuinely mixed text.
        assert_eq!(
            resolve_language("ok", Some("vi"), &vi_en(), true, &cfg()),
            "vi"
        );
        let mixed = "Ok let's sync on the roadmap, sau đó chúng ta release bản mới";
        assert!(matches!(detect(mixed, &cfg()), Detected::Mixed(_)));
        assert_eq!(
            resolve_language(mixed, Some("vi"), &vi_en(), true, &cfg()),
            "vi"
        );
        assert_eq!(
            resolve_language(mixed, Some("en"), &vi_en(), true, &cfg()),
            "en"
        );
    }

    #[test]
    fn resolve_multi_takes_any_confident_detection() {
        let l = resolve_language(
            "Tôi nghĩ chúng ta nên bắt đầu",
            Some("en"),
            &vi_en(),
            false,
            &cfg(),
        );
        assert_eq!(l, "vi");
    }

    #[test]
    fn resolve_fills_in_a_missing_language() {
        assert_eq!(
            resolve_language(
                "see you tomorrow then",
                Some("auto"),
                &vi_en(),
                false,
                &cfg()
            ),
            "en"
        );
        assert_eq!(
            resolve_language("cảm ơn mọi người", None, &vi_en(), false, &cfg()),
            "vi"
        );
    }

    #[test]
    fn resolve_unknown_falls_back_to_primary() {
        assert_eq!(
            resolve_language("1 2 3", None, &vi_en(), false, &cfg()),
            "vi"
        );
    }

    #[test]
    fn other_languages_pass_through() {
        let allowed = vec!["vi".to_string(), "ja".to_string()];
        assert_eq!(
            resolve_language("こんにちは", Some("ja"), &allowed, false, &cfg()),
            "ja"
        );
    }

    #[test]
    fn relabel_english_from_a_vi_speaker() {
        assert_eq!(
            relabel("Morning is great today.", "vi", &vi_en(), &cfg()),
            Some("en")
        );
        assert_eq!(
            relabel("Let's move on to the next item", "vi", &vi_en(), &cfg()),
            Some("en")
        );
    }

    #[test]
    fn relabel_leaves_french_alone() {
        assert!(other_latin(
            "the story avec mes bots du coup cette semaine."
        ));
        assert_eq!(
            relabel(
                "the story avec mes bots du coup cette semaine.",
                "vi",
                &vi_en(),
                &cfg()
            ),
            None
        );
        assert!(!other_latin("Let's move on to the next item"));
        assert!(!other_latin("Chúng ta cần deploy lên production"));
    }

    #[test]
    fn relabel_vietnamese_from_an_en_speaker() {
        assert_eq!(
            relabel("Anh làm gì vậy?", "en", &vi_en(), &cfg()),
            Some("vi")
        );
    }

    #[test]
    fn relabel_keeps_code_switching_short_lines_and_other_rooms() {
        // Vietnamese with English terms stays Vietnamese.
        assert_eq!(
            relabel("Anh deploy cái backend API nha", "vi", &vi_en(), &cfg()),
            None
        );
        // Too short to prove anything.
        assert_eq!(relabel("OK thanks", "vi", &vi_en(), &cfg()), None);
        // Agreeing text.
        assert_eq!(
            relabel("Chúng ta bắt đầu nhé", "vi", &vi_en(), &cfg()),
            None
        );
        // The room has no English: never propose it.
        let vi_ja = vec!["vi".to_string(), "ja".to_string()];
        assert_eq!(
            relabel("Morning is great today.", "vi", &vi_ja, &cfg()),
            None
        );
        // Other languages are not touched.
        assert_eq!(
            relabel("Morning is great today.", "ja", &vi_en(), &cfg()),
            None
        );
    }
}
