#!/bin/sh
set -e
# AudioContext needs an output device; a null sink is enough.
pulseaudio --daemonize --exit-idle-time=-1 >/dev/null 2>&1 || true
pactl load-module module-null-sink sink_name=null >/dev/null 2>&1 || true
if [ -n "$MEET_BOT_SERVICE_TOKEN" ]; then
  # Worker mode: claims bots from the API; each bot gets its own Xvfb display.
  exec node /app/worker.cjs
fi
# One-shot mode (MEET_URL=...): single bot on :99.
Xvfb :99 -screen 0 1280x800x24 -nolisten tcp >/dev/null 2>&1 &
sleep 1
exec node /app/join.cjs
