// Meet bot -> WarpTalk STT (prototype). Attaches to a Chrome that is ALREADY in the Meet call
// (joined without CDP, see docs/architecture/meet-bot.md), captures each received <audio> track
// as PCM16 16 kHz, cuts utterances with a simple energy VAD and streams them to the copilot
// audio socket on channels bot0..bot2. Each commit carries the speaker name Meet shows in its
// captions while that track was talking.
//
//   API_URL=http://localhost:8090 BOT_EMAIL=demo-host@example.com BOT_PASSWORD=... \
//   MEET_URL=https://meet.google.com/xxx node apps/meet-bot/bot.cjs
//
// Env: CDP_PORT (9333), SESSION_ID (reuse a copilot session instead of creating one),
// LANG_ME / LANG_OTHERS (vi / en), VAD_DB (-48), BOT_NAME (WarpTalk Bot, excluded as speaker).
const path = require('node:path');
const { chromium } = (() => { try { return require('playwright-core'); } catch { return require(path.join(__dirname, '../web/node_modules/playwright')); } })();

const API = (process.env.API_URL || 'http://localhost:8090').replace(/\/$/, '') + '/api/v1';
const CDP_PORT = Number(process.env.CDP_PORT || 9333);
const BOT_NAME = process.env.BOT_NAME || 'WarpTalk Bot';
const VAD_DB = Number(process.env.VAD_DB || -48);
const log = (...a) => console.log(new Date().toISOString().slice(11, 23), ...a);

// Worker mode (worker.cjs): BOT_ID + BOT_SERVICE_TOKEN + WORKER_ID, the ticket comes from the internal
// bot endpoint. Dev mode: BOT_EMAIL/BOT_PASSWORD log in as a user and create a session.
const BOT_ID = process.env.BOT_ID;
const SERVICE_TOKEN = process.env.BOT_SERVICE_TOKEN;
const WORKER_ID = process.env.WORKER_ID;
// Leave when nobody else has been in the call for this long (after someone was there / after joining).
const ALONE_S = Number(process.env.ALONE_TIMEOUT_S || 120);
const EMPTY_START_S = Number(process.env.EMPTY_START_TIMEOUT_S || 600);
const report = (status, detail) => { try { process.send?.({ status, detail }); } catch { /* no worker */ } };
let leaving = false;

async function api(method, p, token, body, extraHeaders = {}) {
  const r = await fetch(API + p, {
    method,
    headers: { 'content-type': 'application/json', ...(token ? { authorization: `Bearer ${token}` } : {}), ...extraHeaders },
    body: body ? JSON.stringify(body) : undefined,
  });
  const text = await r.text();
  if (!r.ok) { const e = new Error(`${method} ${p} -> ${r.status} ${text.slice(0, 200)}`); e.status = r.status; throw e; }
  return text ? JSON.parse(text) : null;
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// Single-use ticket from the worker endpoint; the worker may still be reporting in_call, so retry 409.
async function workerTicket() {
  for (let i = 0; ; i++) {
    try {
      return await api('POST', `/copilot/internal/bots/${BOT_ID}/audio-ticket`, null, { workerId: WORKER_ID }, { 'x-bot-token': SERVICE_TOKEN });
    } catch (e) {
      if (e.status === 409 && i < 15) { await sleep(1000); continue; }
      throw e;
    }
  }
}

// In-page capture. Every track gets a ScriptProcessor at 16 kHz (the AudioContext resamples);
// chunks of 2048 samples (128 ms) are gated by RMS with pre-roll and a 768 ms hangover.
const CAPTURE = (vadDb) => {
  const ctx = new AudioContext({ sampleRate: 16000 });
  const slots = [null, null, null]; // track id per bot channel
  const CHUNK = 2048, HANG = 6, MIN_CHUNKS = 3, MAX_CHUNKS = 117; // ~15 s
  const b64 = (i16) => {
    const u8 = new Uint8Array(i16.buffer); let s = '';
    for (let i = 0; i < u8.length; i += 0x8000) s += String.fromCharCode.apply(null, u8.subarray(i, i + 0x8000));
    return btoa(s);
  };
  const attach = (track) => {
    const ch = slots.findIndex((t) => t === null || t.readyState === 'ended');
    if (ch < 0) return;
    slots[ch] = track;
    const src = ctx.createMediaStreamSource(new MediaStream([track]));
    const proc = ctx.createScriptProcessor(CHUNK, 1, 1);
    const mute = ctx.createGain(); mute.gain.value = 0;
    src.connect(proc); proc.connect(mute); mute.connect(ctx.destination);
    let st = { on: false, n: 0, quiet: 0, start: 0, prev: null };
    proc.onaudioprocess = (e) => {
      const f = e.inputBuffer.getChannelData(0);
      let s = 0; for (let i = 0; i < f.length; i++) s += f[i] * f[i];
      const db = 20 * Math.log10(Math.sqrt(s / f.length) || 1e-9);
      const pcm = new Int16Array(f.length);
      for (let i = 0; i < f.length; i++) pcm[i] = Math.max(-32768, Math.min(32767, Math.round(f[i] * 32767)));
      const now = Date.now();
      const loud = db > vadDb;
      if (!st.on) {
        if (loud) {
          st = { on: true, n: 0, quiet: 0, start: now - 256, prev: null };
          if (st.prev) window.__wtAudio(JSON.stringify({ ch, pcm: b64(st.prev) }));
        } else { st.prev = pcm; return; }
      }
      window.__wtAudio(JSON.stringify({ ch, pcm: b64(pcm) }));
      st.n++; st.quiet = loud ? 0 : st.quiet + 1;
      if (st.quiet >= HANG || st.n >= MAX_CHUNKS) {
        const ok = st.n - st.quiet >= MIN_CHUNKS;
        window.__wtAudio(JSON.stringify({ ch, end: ok ? 'commit' : 'discard', start: st.start, stop: now }));
        st = { on: false, n: 0, quiet: 0, start: 0, prev: null };
      }
    };
    console.log('[wt] track', track.id, '-> bot' + ch);
  };
  const seen = new Set();
  const scan = () => {
    if (ctx.state === 'suspended') ctx.resume().catch(() => {});
    for (const el of document.querySelectorAll('audio')) {
      for (const t of el.srcObject?.getAudioTracks?.() || []) {
        if (!seen.has(t.id)) { seen.add(t.id); attach(t); }
      }
    }
  };
  scan(); setInterval(scan, 1000);
};

// Current caption speaker: last caption line that equals a participant tile name.
const SPEAKER = (botName) => {
  const names = new Set([...document.querySelectorAll('[data-participant-id]')]
    .map((el) => el.innerText.split('\n')[0].trim()).filter((n) => n && n !== botName));
  const region = document.querySelector('[role="region"][aria-label*="aption"]');
  if (!region) return { speaker: null, names: [...names], captions: false };
  let speaker = null;
  for (const l of region.innerText.split('\n')) if (names.has(l.trim())) speaker = l.trim();
  return { speaker, names: [...names], captions: true };
};

// Call state from the DOM: in the call, the "you left / removed / meeting ended" screens.
const CALL_STATE = () => {
  const t = document.body?.innerText || '';
  if (/You've been removed from the meeting|Someone has removed you/i.test(t)) return 'removed';
  if (/The call has ended|This call has ended|meeting has ended|You left the meeting|You've left the meeting/i.test(t)) return 'ended';
  if (document.querySelector('button[aria-label="Leave call"]')) return 'in_call';
  return 'unknown';
};

(async () => {
  const cdp = await chromium.connectOverCDP(`http://127.0.0.1:${CDP_PORT}`);
  const page = cdp.contexts()[0].pages().find((p) => p.url().includes('meet.google.com'));
  if (!page) throw new Error('no meet.google.com tab in the Chrome on port ' + CDP_PORT);
  const meetUrl = process.env.MEET_URL || page.url().replace(/\?.*$/, '');
  const langMe = process.env.LANG_ME || 'vi';
  const langOthers = process.env.LANG_OTHERS || 'en';

  // Session + a way to get single-use audio tickets (one per socket, so reconnects need a new one).
  let sessionId = process.env.SESSION_ID;
  let startedAt = Date.now();
  let nextTicket;
  if (BOT_ID && SERVICE_TOKEN && WORKER_ID) {
    const first = await workerTicket();
    sessionId = first.sessionId;
    startedAt = Date.parse(first.sessionStartedAt) || startedAt;
    let pending = first;
    nextTicket = async () => { if (pending) { const t = pending; pending = null; return t.ticket; } return (await workerTicket()).ticket; };
  } else {
    const login = await api('POST', '/auth/login', null, { email: process.env.BOT_EMAIL, password: process.env.BOT_PASSWORD });
    const token = login.accessToken;
    if (!sessionId) {
      const ws = await api('GET', '/workspaces', token);
      const wsId = (Array.isArray(ws) ? ws : ws.items || ws.workspaces || [])[0]?.id;
      if (!wsId) throw new Error('user has no workspace');
      const s = await api('POST', '/copilot/sessions', token, {
        workspaceId: wsId, title: 'Meet bot ' + new Date().toISOString().slice(0, 16), platform: 'google_meet',
        meetingUrl: meetUrl, languages: { me: langMe, others: langOthers },
        displayNames: { me: 'Tôi', others: 'Others' },
      });
      sessionId = s.id;
      startedAt = Date.parse(s.startedAt || s.createdAt) || startedAt;
    }
    nextTicket = async () => (await api('POST', `/copilot/sessions/${sessionId}/audio-ticket`, token)).ticket;
  }
  log('copilot session', sessionId);

  // Hang up in Meet (click "Leave call"), close the socket, tell the worker, exit.
  const finish = async (status, detail) => {
    if (leaving) return;
    leaving = true;
    log('leaving:', status, detail || '');
    await page.click('button[aria-label="Leave call"]', { timeout: 3000 }).catch(() => {});
    try { sock?.close(1000, 'bot left'); } catch { /* closed */ }
    report(status, detail);
    setTimeout(() => process.exit(status === 'failed' ? 1 : 0), 500);
  };
  process.on('message', (m) => { if (m?.type === 'leave') finish('ended', m.reason || 'leave_requested'); });
  for (const sig of ['SIGINT', 'SIGTERM']) process.on(sig, () => finish('ended', 'stopped'));

  // Audio socket with reconnect: audio produced while it is down is dropped (no backlog).
  let sock = null;
  let fails = 0;
  const connect = async () => {
    const ticket = await nextTicket();
    const wsUrl = API.replace(/^http/, 'ws') + `/copilot/sessions/${sessionId}/audio?token=${encodeURIComponent(ticket)}`;
    const s = new WebSocket(wsUrl);
    s.binaryType = 'arraybuffer';
    await new Promise((ok, bad) => { s.onopen = ok; s.onerror = (e) => bad(new Error('ws error ' + (e.message || ''))); });
    s.send(JSON.stringify({ type: 'hello', runId: 'meetbot-' + sessionId.slice(0, 8), languageMode: 'auto', languages: [...new Set([langMe, langOthers])] }));
    s.onmessage = (m) => {
      if (typeof m.data !== 'string') return;
      const msg = JSON.parse(m.data);
      if (msg.type === 'segment') log(`[${msg.channel}] ${msg.text}`);
      else if (msg.type === 'error') log('server error', msg.code, msg.message);
      else if (msg.type !== 'partial' && msg.type !== 'pong') log('server', msg.type);
    };
    s.onclose = (e) => {
      log('socket closed', e.code, e.reason);
      if (leaving) return;
      // 4xxx from the server = the session is over or the ticket is bad: no point retrying.
      if (e.code >= 4000 && e.code < 5000) { finish('ended', `socket_closed_${e.code}`); return; }
      reconnect();
    };
    sock = s;
    fails = 0;
  };
  const reconnect = async () => {
    while (!leaving) {
      fails++;
      if (fails > 8) { finish('failed', 'audio_socket_lost'); return; }
      await sleep(Math.min(30000, 1000 * 2 ** fails));
      try { await connect(); log('socket reconnected'); return; } catch (e) { log('reconnect failed', e.message); }
    }
  };
  await connect();
  setInterval(() => sock?.readyState === 1 && sock.send('{"type":"ping"}'), 15000);

  // Caption speaker samples (wall time) for labelling utterances, plus call-state watch.
  const samples = [];
  let lastInfo = '';
  const joinedAt = Date.now();
  let lastOthersAt = 0;
  let sawOthers = false;
  let lastInCallAt = Date.now();
  setInterval(async () => {
    if (leaving) return;
    const r = await page.evaluate(SPEAKER, BOT_NAME).catch(() => null);
    if (!r) return;
    samples.push({ t: Date.now(), s: r.speaker, names: r.names });
    while (samples.length && samples[0].t < Date.now() - 60000) samples.shift();
    const info = `captions=${r.captions} people=${r.names.join(', ')}`;
    if (info !== lastInfo) { log(info); lastInfo = info; }
    if (r.names.length) { lastOthersAt = Date.now(); sawOthers = true; }
  }, 200);
  // Meeting over / kicked / alone: checked every 2 s.
  setInterval(async () => {
    if (leaving) return;
    const st = await page.evaluate(CALL_STATE).catch(() => 'gone');
    if (st === 'gone') return finish('ended', 'browser_closed');
    if (st === 'removed') return finish('ended', 'removed_from_meeting');
    if (st === 'ended') return finish('ended', 'meeting_ended');
    const now = Date.now();
    // No "Leave call" button for 30 s and no known screen: the call UI is gone.
    if (st === 'in_call') lastInCallAt = now;
    else if (now - lastInCallAt > 30000) return finish('ended', 'call_ui_gone');
    if (sawOthers && now - lastOthersAt > ALONE_S * 1000) return finish('ended', 'alone_in_call');
    if (!sawOthers && now - joinedAt > EMPTY_START_S * 1000) return finish('ended', 'nobody_joined');
  }, 2000);
  const speakerFor = (start, stop) => {
    const votes = new Map();
    let names = [];
    for (const x of samples) {
      if (x.t < start - 500 || x.t > stop + 300) continue;
      names = x.names;
      if (x.s) votes.set(x.s, (votes.get(x.s) || 0) + 1);
    }
    const top = [...votes].sort((a, b) => b[1] - a[1])[0];
    if (top) return top[0];
    return names.length === 1 ? names[0] : null; // one other person in the call = it was them
  };

  const seq = [0, 0, 0];
  await page.exposeFunction('__wtAudio', (json) => {
    if (sock?.readyState !== 1) return;
    const m = JSON.parse(json);
    if (m.pcm) {
      const pcm = Buffer.from(m.pcm, 'base64');
      const frame = Buffer.alloc(pcm.length + 1);
      frame[0] = 2 + m.ch; pcm.copy(frame, 1);
      sock.send(frame);
    } else if (m.end === 'commit') {
      const speaker = speakerFor(m.start, m.stop);
      sock.send(JSON.stringify({ type: 'commit', channel: 'bot' + m.ch, seq: ++seq[m.ch],
        startMs: Math.max(0, m.start - startedAt), endMs: Math.max(0, m.stop - startedAt), speaker }));
      log(`bot${m.ch} utterance ${((m.stop - m.start) / 1000).toFixed(1)}s speaker=${speaker ?? '?'}`);
    } else if (m.end === 'discard') {
      sock.send(JSON.stringify({ type: 'discard', channel: 'bot' + m.ch }));
    }
  });
  page.on('console', (c) => c.text().startsWith('[wt]') && log(c.text()));
  page.on('close', () => finish('ended', 'page_closed'));
  await page.evaluate(CAPTURE, VAD_DB);
  // Captions give the speaker names; make sure they are on.
  const cap = await page.evaluate(SPEAKER, BOT_NAME);
  if (!cap.captions) { await page.keyboard.press('c').catch(() => {}); log('pressed c (captions on)'); }
  log('streaming');
})().catch((e) => { console.error(e.message); report('failed', 'bot_error: ' + e.message.slice(0, 300)); setTimeout(() => process.exit(1), 300); });
