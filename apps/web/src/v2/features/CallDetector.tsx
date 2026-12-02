import { useEffect } from 'react';
import { hasClientSession } from '@/lib/auth/client-session';
import { defaultReadingLanguage } from '@v2/lib/languages';
import { farSideForStoredLanguages } from '@/lib/language/meeting-languages-store';
import { getNative, type AudioApp, type NativeEvent, type OverlayState } from '@v2/lib/native';

/**
 * Auto-detect (macOS app, main UI only): when a Google Meet call tab or a Microsoft Teams call (desktop
 * app or teams.microsoft.com in a browser) is open and no copilot runs, show the pill with "Start WarpTalk".
 * Start opens /external in copilot mode for that call (Meet: its link; Teams: no link, that app's audio);
 * X dismisses that call for this app session. /external itself never mounts this.
 */
const POLL_MS = 4000;
const DISMISSED_KEY = 'warptalk.callDetector.dismissed';

function dismissed(): string[] {
  try {
    const v: unknown = JSON.parse(sessionStorage.getItem(DISMISSED_KEY) ?? '[]');
    return Array.isArray(v) ? v.filter((x): x is string => typeof x === 'string') : [];
  } catch {
    return [];
  }
}

function undismiss(keys: string[]) {
  if (!keys.length) return;
  try {
    sessionStorage.setItem(DISMISSED_KEY, JSON.stringify(dismissed().filter((c) => !keys.includes(c))));
  } catch {
    /* ignore */
  }
}

/** A detected call: Meet by its code, Teams (no code) by its app, so the next Teams call prompts again. */
interface DetectedCall { key: string; provider: 'google_meet' | 'teams'; label: string; code?: string; bundleId: string }

const TEAMS_KEY_PREFIX = 'teams:';

export function detectedCall(a: AudioApp): DetectedCall | null {
  if (!a.callOpen) return null;
  if (a.callCode) return { key: a.callCode, provider: 'google_meet', label: 'Google Meet', code: a.callCode, bundleId: a.bundleId };
  if (a.callProvider === 'teams') return { key: `${TEAMS_KEY_PREFIX}${a.bundleId}`, provider: 'teams', label: 'Microsoft Teams', bundleId: a.bundleId };
  return null;
}

function dismiss(code: string) {
  try {
    sessionStorage.setItem(DISMISSED_KEY, JSON.stringify([...dismissed().filter((c) => c !== code), code].slice(-20)));
  } catch {
    /* private mode: the prompt may come back, harmless */
  }
}

function promptState(app: string, code: string): OverlayState {
  return {
    title: app, status: 'ready', myLang: defaultReadingLanguage(), farLang: 'auto', micOn: true,
    lines: [], suggestions: [], followUps: [], suggestionsAvailable: false, prompt: { app, code },
  };
}

export function CallDetector() {
  useEffect(() => {
    const native = getNative();
    if (!native?.openOverlayWindow || !native.pushOverlayState) return;
    let shown: DetectedCall | null = null;
    let missing = 0;
    let stopped = false;
    let selfClosing = false;

    const close = () => {
      if (!shown) return;
      shown = null;
      selfClosing = true;
      void native.closeOverlayWindow?.().catch(() => undefined).finally(() => { selfClosing = false; });
    };

    const poll = async () => {
      if (stopped || !hasClientSession()) return;
      const path = window.location.pathname;
      if (path.startsWith('/external') || path.startsWith('/overlay')) return;
      const apps = await native.listAudioApps().catch(() => []);
      // A dismissed Teams call has no code: forget it once that app is out of the call, so its next call prompts.
      const live = new Set(apps.flatMap((a) => { const c = detectedCall(a); return c ? [c.key] : []; }));
      undismiss(dismissed().filter((k) => k.startsWith(TEAMS_KEY_PREFIX) && !live.has(k)));
      const skip = dismissed();
      const calls = apps.flatMap((a) => { const c = detectedCall(a); return c && !skip.includes(c.key) ? [c] : []; });
      // Meet first (it has a link), then Teams.
      const call = calls.find((c) => c.provider === 'google_meet') ?? calls[0];
      if (stopped) return;
      if (!call) {
        // Window titles flicker while tabs switch; close only after two empty polls in a row.
        if (shown && ++missing >= 2) close();
        return;
      }
      missing = 0;
      if (shown?.key === call.key) return;
      shown = call;
      await native.pushOverlayState?.(promptState(call.label, call.code ?? '')).catch(() => null);
      await native.openOverlayWindow?.().catch(() => undefined);
    };

    const onEvent = (e: Event) => {
      const d = (e as CustomEvent<NativeEvent>).detail;
      if (d?.type !== 'overlay-command' || !shown) return;
      const call = shown;
      if (d.command === 'start') {
        dismiss(call.key); // back on the main UI after the meeting, the same call does not prompt again
        shown = null;
        const q = new URLSearchParams({
          // A remembered single-language meeting pins STT (auto-detect drifts on one-language calls).
          far: farSideForStoredLanguages(), listen: defaultReadingLanguage(), auto: '1', title: call.label,
          // Teams calls have no readable link: /external captures that app instead.
          ...(call.code ? { link: `https://meet.google.com/${call.code}` } : { app: call.bundleId }),
        });
        void native.pushOverlayState?.({ ...promptState(call.label, call.code ?? ''), prompt: undefined, status: 'connecting' }).catch(() => null);
        window.location.assign(`/external?${q.toString()}`);
      } else if (d.command === 'dismiss' || (d.command === 'closed' && !selfClosing)) {
        dismiss(call.key);
        close();
      }
    };

    window.addEventListener('warptalk-native', onEvent);
    void poll();
    const t = window.setInterval(() => void poll(), POLL_MS);
    return () => {
      stopped = true;
      window.clearInterval(t);
      window.removeEventListener('warptalk-native', onEvent);
    };
  }, []);
  return null;
}
