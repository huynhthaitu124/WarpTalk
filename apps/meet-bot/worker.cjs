// WarpBot worker: claims queued meeting bots from the API and runs each one (join.cjs -> bot.cjs) in
// its own Chrome profile, CDP port and X display. Reports every state change and a heartbeat to the
// API; stops a bot when the API answers `leave: true` (user pressed Leave, session ended).
//
//   API_URL=http://api:8090 MEET_BOT_SERVICE_TOKEN=... node apps/meet-bot/worker.cjs
//
// Env: WORKER_ID (hostname-pid), MAX_BOTS (1), POLL_S (3), HEARTBEAT_S (30), HIDE (xvfb in Docker),
// DISPLAY_BASE (100: bot n gets :100+n when HIDE=xvfb), CDP_PORT_BASE (9400).
const { fork, spawn } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const API = (process.env.API_URL || 'http://localhost:8090').replace(/\/$/, '') + '/api/v1';
const TOKEN = process.env.MEET_BOT_SERVICE_TOKEN || '';
const WORKER_ID = process.env.WORKER_ID || `${os.hostname()}-${process.pid}`;
const MAX_BOTS = Math.max(1, Number(process.env.MAX_BOTS || 1));
const POLL = Number(process.env.POLL_S || 3) * 1000;
const HEARTBEAT = Number(process.env.HEARTBEAT_S || 30) * 1000;
const XVFB = (process.env.HIDE || 'window') === 'xvfb';
const DISPLAY_BASE = Number(process.env.DISPLAY_BASE || 100);
const CDP_BASE = Number(process.env.CDP_PORT_BASE || 9400);
const log = (...a) => console.log(new Date().toISOString().slice(0, 23), '[worker]', ...a);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
if (TOKEN.length < 24) { console.error('MEET_BOT_SERVICE_TOKEN (24+ chars) is required'); process.exit(2); }

async function call(p, body) {
  const r = await fetch(API + p, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-bot-token': TOKEN },
    body: JSON.stringify({ workerId: WORKER_ID, ...body }),
    signal: AbortSignal.timeout(15000),
  });
  if (r.status === 204) return null;
  const text = await r.text();
  if (!r.ok) { const e = new Error(`${p} -> ${r.status} ${text.slice(0, 200)}`); e.status = r.status; throw e; }
  return text ? JSON.parse(text) : null;
}

const slots = new Array(MAX_BOTS).fill(null); // running bot per slot
let stopping = false;

async function run(slot, job) {
  const bot = job.bot;
  const tag = `[bot ${bot.id.slice(0, 8)} s${slot}]`;
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'warpbot-'));
  const env = {
    ...process.env,
    MEET_URL: bot.meetingUrl, BOT_NAME: bot.botName, CDP_PORT: String(CDP_BASE + slot), PROFILE_DIR: profile,
    BOT_ID: bot.id, BOT_SERVICE_TOKEN: TOKEN, WORKER_ID, LANG_ME: job.languageMe, LANG_OTHERS: job.languageOthers,
    API_URL: API.replace(/\/api\/v1$/, ''),
  };
  delete env.MEET_BOT_SERVICE_TOKEN;
  let xvfb = null;
  if (XVFB) {
    const display = `:${DISPLAY_BASE + slot}`;
    xvfb = spawn('Xvfb', [display, '-screen', '0', '1280x800x24', '-nolisten', 'tcp'], { stdio: 'ignore' });
    env.DISPLAY = display;
    await sleep(800);
  }
  const state = { status: 'joining', detail: null, final: false };
  const child = fork(path.join(__dirname, 'join.cjs'), [], { env, stdio: ['ignore', 'pipe', 'pipe', 'ipc'] });
  for (const s of [child.stdout, child.stderr]) s.on('data', (d) => process.stdout.write(d.toString().split('\n').filter(Boolean).map((l) => `${tag} ${l}\n`).join('')));
  slots[slot] = { id: bot.id, child };
  log(tag, 'started', bot.meetingUrl, 'session', bot.sessionId);

  const send = async (status, detail) => {
    try {
      const r = await call(`/copilot/internal/bots/${bot.id}/status`, { status, detail: detail || undefined });
      if (r?.leave && !state.final) { log(tag, 'API asked to leave'); child.send?.({ type: 'leave', reason: 'leave_requested' }); setTimeout(() => child.kill('SIGTERM'), 15000); }
      return r;
    } catch (e) {
      log(tag, 'status report failed:', e.message);
      // 404/409: the bot is gone or owned elsewhere (reaped as worker_lost): stop it.
      if (e.status === 404 || e.status === 409) child.kill('SIGTERM');
      return null;
    }
  };
  child.on('message', (m) => {
    if (!m?.status || state.final) return;
    state.status = m.status; state.detail = m.detail || null;
    if (m.status === 'ended' || m.status === 'failed') state.final = true;
    log(tag, '->', m.status, m.detail || '');
    send(m.status, m.detail);
  });
  const beat = setInterval(() => { if (!state.final) send(state.status); }, HEARTBEAT);

  const code = await new Promise((r) => child.on('exit', (c) => r(c)));
  clearInterval(beat);
  if (!state.final) await send(code === 0 ? 'ended' : 'failed', code === 0 ? 'exited' : `worker_child_exit_${code}`);
  try { xvfb?.kill('SIGTERM'); } catch { /* gone */ }
  fs.rmSync(profile, { recursive: true, force: true });
  slots[slot] = null;
  log(tag, 'finished', state.final ? state.status : `exit ${code}`);
}

(async () => {
  log(`worker ${WORKER_ID} up, max ${MAX_BOTS} bot(s), api ${API}`);
  const shutdown = () => {
    if (stopping) return;
    stopping = true;
    log('shutting down: leaving all calls');
    for (const s of slots) s?.child.send?.({ type: 'leave', reason: 'worker_shutdown' });
    setTimeout(() => process.exit(0), 8000).unref();
    const check = setInterval(() => { if (slots.every((s) => !s)) { clearInterval(check); process.exit(0); } }, 300);
  };
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
  let backoff = POLL;
  while (!stopping) {
    const free = slots.findIndex((s) => !s);
    if (free < 0) { await sleep(POLL); continue; }
    try {
      const job = await call('/copilot/internal/bots/claim', {});
      backoff = POLL;
      if (job) { run(free, job).catch((e) => log('bot crashed', e.message)); continue; }
    } catch (e) {
      log('claim failed:', e.message);
      backoff = Math.min(60000, backoff * 2);
      if (e.status === 401 || e.status === 403) log('service token rejected; check MEET_BOT_SERVICE_TOKEN');
    }
    await sleep(backoff);
  }
})();
