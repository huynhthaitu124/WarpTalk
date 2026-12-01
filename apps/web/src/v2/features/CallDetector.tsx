import { useEffect } from 'react';
import { hasClientSession } from '@/lib/auth/client-session';
import { defaultReadingLanguage } from '@v2/lib/languages';
import { farSideForStoredLanguages } from '@/lib/language/meeting-languages-store';
import { getNative, type NativeEvent, type OverlayState } from '@v2/lib/native';

/**
 * Auto-detect (macOS app, main UI only): when a Google Meet call tab is open and no copilot runs,
 * show the pill with "Start WarpTalk". Start opens /external in copilot mode for that Meet link;
 * X dismisses that call code for this app session. /external itself never mounts this.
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
    let shown: string | null = null;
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
      const skip = dismissed();
      const call = apps.find((a) => a.callOpen && a.callCode && !skip.includes(a.callCode));
      if (stopped) return;
      if (!call?.callCode) {
        // Window titles flicker while tabs switch; close only after two empty polls in a row.
        if (shown && ++missing >= 2) close();
        return;
      }
      missing = 0;
      if (shown === call.callCode) return;
      shown = call.callCode;
      await native.pushOverlayState?.(promptState('Google Meet', call.callCode)).catch(() => null);
      await native.openOverlayWindow?.().catch(() => undefined);
    };

    const onEvent = (e: Event) => {
      const d = (e as CustomEvent<NativeEvent>).detail;
      if (d?.type !== 'overlay-command' || !shown) return;
      const code = shown;
      if (d.command === 'start') {
        dismiss(code); // back on the main UI after the meeting, the same call does not prompt again
        shown = null;
        const q = new URLSearchParams({
          // A remembered single-language meeting pins STT (auto-detect drifts on one-language calls).
          far: farSideForStoredLanguages(), listen: defaultReadingLanguage(), auto: '1',
          link: `https://meet.google.com/${code}`, title: 'Google Meet',
        });
        void native.pushOverlayState?.({ ...promptState('Google Meet', code), prompt: undefined, status: 'connecting' }).catch(() => null);
        window.location.assign(`/external?${q.toString()}`);
      } else if (d.command === 'dismiss' || (d.command === 'closed' && !selfClosing)) {
        dismiss(code);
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
