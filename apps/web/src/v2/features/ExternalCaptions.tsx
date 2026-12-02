// Loaded lazily (livekit-client is large). Joins the bridge room as a silent listener: no audio is
// subscribed or played here; the macOS app plays the dub natively and only captions are read.
import { useEffect, useRef, useState } from 'react';
import { LiveKitRoom, useConnectionState, useDataChannel, useLocalParticipant } from '@livekit/components-react';
import { ConnectionState, Track } from 'livekit-client';
import { parseCaption, senderLabel, type CaptionLine } from '@v2/lib/captions';
import type { JoinGrant } from '@v2/lib/schemas';

function Listener({ onCaption }: { onCaption(l: CaptionLine): void }) {
  const seq = useRef(0);
  useDataChannel('captions', (msg) => {
    const line = parseCaption(msg.payload, senderLabel(msg.from) || 'Speaker', ++seq.current);
    if (line) onCaption(line);
  });
  return null;
}

const MIC_WATCHDOG_MS = 3000;
const MIC_MAX_RETRIES = 5;

// The only path that enables the microphone (LiveKitRoom gets `audio={false}`): one in-flight call at a
// time, and a watchdog that retries when `on` but no mic track got published (e.g. getUserMedia failed).
function MicSync({ on }: { on: boolean }) {
  const { localParticipant } = useLocalParticipant();
  const state = useConnectionState();
  const inFlight = useRef(false);
  const mountedAt = useRef(0);
  useEffect(() => { mountedAt.current = performance.now(); }, []);
  const [tick, setTick] = useState(0);
  const retries = useRef(0);

  useEffect(() => {
    if (state !== ConnectionState.Connected) return;
    const since = () => Math.round(performance.now() - mountedAt.current);
    const hasTrack = () => !!localParticipant.getTrackPublication(Track.Source.Microphone)?.track;
    if (!on) retries.current = 0;
    if (!inFlight.current && (on ? !hasTrack() || !localParticipant.isMicrophoneEnabled : localParticipant.isMicrophoneEnabled)) {
      inFlight.current = true;
      console.info(`[mic] set ${on} requested at +${since()}ms`);
      localParticipant
        .setMicrophoneEnabled(on)
        .then(() => console.info(`[mic] set ${on} done at +${since()}ms (track=${hasTrack()})`))
        .catch((e: unknown) => console.warn(`[mic] set ${on} failed at +${since()}ms`, e))
        .finally(() => { inFlight.current = false; });
    }
    if (!on) return;
    const t = setTimeout(() => {
      if (hasTrack() || retries.current >= MIC_MAX_RETRIES) return;
      // Still waiting on getUserMedia/publish: just re-arm the watchdog, do not stack a second call.
      if (inFlight.current) return setTick((n) => n + 1);
      retries.current += 1;
      console.warn(`[mic] no published track at +${since()}ms, retry ${retries.current}`);
      setTick((n) => n + 1);
    }, MIC_WATCHDOG_MS);
    return () => clearTimeout(t);
  }, [localParticipant, on, state, tick]);
  return null;
}

export default function ExternalCaptions({
  grant, onCaption, onConnected, onDisconnected, onError, audio = false,
}: {
  grant: JoinGrant;
  onCaption(l: CaptionLine): void;
  onConnected(): void;
  onDisconnected(): void;
  onError(message: string): void;
  /** Publish the microphone (copilot mode; needs a non-listener grant). */
  audio?: boolean;
}) {
  return (
    <LiveKitRoom
      serverUrl={grant.serverUrl}
      token={grant.token}
      connect
      audio={false}
      video={false}
      connectOptions={{ autoSubscribe: false }}
      options={{
        publishDefaults: { stopMicTrackOnMute: true },
        // No browser voice processing: with echoCancellation on, WebKit opens the mic through macOS
        // VoiceProcessingIO, which fights the meeting app's own voice-processed mic (a tester's Teams mic
        // went silent to the call until WarpTalk quit) and ducks the meeting audio. Nothing is played in
        // this web view, so there is no echo here to cancel.
        audioCaptureDefaults: { echoCancellation: false, noiseSuppression: false, autoGainControl: false },
      }}
      onConnected={onConnected}
      onDisconnected={onDisconnected}
      onError={(e) => onError(e.message)}
    >
      <Listener onCaption={onCaption} />
      <MicSync on={audio} />
    </LiveKitRoom>
  );
}
