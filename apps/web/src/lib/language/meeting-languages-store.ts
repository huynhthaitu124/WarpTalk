// The meeting languages the user last confirmed in "Add WarpBot" (or the pill flow reuses).
// One language means a single-language meeting: STT is pinned to it instead of auto-detect.
const STORAGE_KEY = "warptalk.addWarpBot.languages";

export function storedMeetingLanguages(): string[] | null {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : null;
    return Array.isArray(parsed) && parsed.length && parsed.every((c) => typeof c === "string")
      ? (parsed as string[])
      : null;
  } catch {
    return null;
  }
}

export function rememberMeetingLanguages(codes: string[]) {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(codes));
  } catch {
    // Best effort: the picker still works, it just forgets the choice.
  }
}

/** The far-side (STT) language for a new meeting: the one declared language, else "auto". */
export function farSideForStoredLanguages(): string {
  const langs = storedMeetingLanguages();
  return langs?.length === 1 ? langs[0]! : "auto";
}
