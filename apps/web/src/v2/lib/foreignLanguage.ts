/**
 * Spots a far-side language that is not in the meeting's language list, so the pill can offer to
 * add it. A single-language meeting pins STT to that language: French speech then comes out as
 * French mixed with made-up Vietnamese. The text still shows the French, which is what this reads.
 *
 * Deliberately small: script ranges for non-Latin languages, frequent function words for the Latin
 * ones. Vietnamese and English never come out of it (they are what the pinned STT writes anyway).
 */

const SCRIPTS: [RegExp, string][] = [
  [/[぀-ヿ]/g, 'ja'],
  [/[가-힯]/g, 'ko'],
  [/[一-鿿]/g, 'zh'],
  [/[฀-๿]/g, 'th'],
  [/[Ѐ-ӿ]/g, 'ru'],
  [/[؀-ۿ]/g, 'ar'],
];
/** Letters of a script a line needs before it counts (stray "います" fragments do not). */
const SCRIPT_MIN_CHARS = 6;

const STOP: Record<string, string[]> = {
  fr: ['les', 'des', 'du', 'avec', 'mes', 'est', 'je', "c'est", 'une', 'pour', 'que', 'qui', 'dans', 'cette', 'ce', 'pas', 'sur', 'aux', 'donc', 'mais', 'nous', 'vous', 'ils', 'elle', 'comme', 'très', 'être', 'sont', 'leur', 'ici', 'alors', 'voilà', 'oui', 'merci', 'le', 'et', 'il', "j'ai", 'parce', 'aussi', 'encore', 'toujours', 'évidemment', 'au'],
  es: ['el', 'los', 'las', 'del', 'que', 'por', 'para', 'con', 'una', 'pero', 'muy', 'es', 'está', 'esto', 'eso', 'como', 'más', 'sí', 'gracias', 'también', 'porque', 'nosotros', 'usted', 'hay', 'tiene', 'y'],
  de: ['der', 'die', 'das', 'und', 'ist', 'nicht', 'ich', 'wir', 'sie', 'mit', 'auf', 'für', 'ein', 'eine', 'auch', 'aber', 'oder', 'wenn', 'dass', 'haben', 'sind', 'noch', 'schon', 'danke', 'ja', 'genau'],
  pt: ['não', 'você', 'uma', 'com', 'para', 'mas', 'muito', 'também', 'então', 'obrigado', 'isso', 'está', 'são', 'nós', 'ele', 'ela', 'do', 'da', 'dos', 'das', 'em', 'que'],
  it: ['il', 'gli', 'della', 'che', 'non', 'sono', 'anche', 'perché', 'grazie', 'questo', 'questa', 'molto', 'allora', 'ecco', 'noi', 'voi', 'con', 'per', 'una', 'è'],
};
/** Vietnamese-only letters: a line with them is Vietnamese (French shares é/à/è, not these). */
const VI_ONLY = /[ăâđêôơưĂÂĐÊÔƠƯẠ-ỹ]/;
const EN_STOP = new Set(['the', 'and', 'is', 'are', 'was', 'to', 'of', 'in', 'on', 'for', 'with', 'this', 'that', 'it', 'we', 'you', 'they', 'have', 'has', 'not', 'but', 'so', 'will', 'can', 'what', 'how', 'there', 'just', 'about']);
/** Function words of one language a line needs, and their least share of its words. */
const STOP_MIN_HITS = 2;
const STOP_MIN_SHARE = 0.2;

/** The non-vi/en language a line is clearly written in, else null. */
export function foreignLanguageOf(text: string): string | null {
  for (const [re, code] of SCRIPTS) {
    if ((text.match(re)?.length ?? 0) >= SCRIPT_MIN_CHARS) return code;
  }
  const words = text.toLowerCase().split(/[^\p{L}']+/u).filter(Boolean);
  if (words.length < 4) return null;
  // Vietnamese letters in more than a word or two: Vietnamese with a borrowed term.
  if (words.filter((w) => VI_ONLY.test(w)).length > 1) return null;
  const en = words.filter((w) => EN_STOP.has(w)).length;
  let best: string | null = null;
  let bestHits = 0;
  for (const [code, list] of Object.entries(STOP)) {
    const hits = words.filter((w) => list.includes(w)).length;
    if (hits > bestHits) { best = code; bestHits = hits; }
  }
  if (!best || bestHits < STOP_MIN_HITS || bestHits / words.length < STOP_MIN_SHARE || en >= bestHits) return null;
  return best;
}

/** Lines of one foreign language (in the window) before the pill asks. */
export const FOREIGN_MIN_LINES = 3;
/** Only lines this recent count: one stray line every few minutes is not a speaker. */
export const FOREIGN_WINDOW_MS = 3 * 60_000;

/** English name of a language code ("fr" -> "French"). */
export function languageName(code: string): string {
  try {
    return new Intl.DisplayNames(['en'], { type: 'language' }).of(code) ?? code.toUpperCase();
  } catch {
    return code.toUpperCase();
  }
}
