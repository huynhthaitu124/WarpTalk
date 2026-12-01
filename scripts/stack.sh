#!/bin/bash
# One command for testers: the whole WarpTalk backend in Docker (postgres, redis, qdrant, livekit,
# pipeline, migrator, api, worker, web). No Rust/Node toolchain needed on the host.
#
#   scripts/stack.sh up       # build (or pull if GHCR_TOKEN is set), start everything, wait for the API
#   scripts/stack.sh up --build   # always build from this checkout (STACK_BUILD=1)
#   scripts/stack.sh down     # stop (data volumes are kept)
#   scripts/stack.sh logs [service...]
#   scripts/stack.sh status
#   scripts/stack.sh doctor   # check every service + the OpenAI key (also runs after "up")
#
# Ports on the host (change in deploy/docker/.env): API 8090, web 3000, LiveKit 7880/7881 + UDP 50000-50100,
# Postgres 5432, Redis 6379, Qdrant 6333/6334. The macOS app talks to http://localhost:8090 by default.
# On first start it also creates demo-host@example.com / demo-guest@example.com (password Demo!Pass123; SKIP_DEMO_SEED=1 to skip).
set -euo pipefail
trap 'printf "\033[1;31mLOI:\033[0m stack.sh dung o dong %s (lenh: %s)\n" "$LINENO" "$BASH_COMMAND" >&2' ERR

cd "$(dirname "$0")/.."
COMPOSE_FILE=deploy/docker/docker-compose.yml
ENV_FILE=deploy/docker/.env
CMD="${1:-up}"; shift || true

say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m!! \033[0m %s\n' "$*"; }
die()  { printf '\033[1;31mLOI:\033[0m %s\n' "$*" >&2; exit 1; }

command -v docker >/dev/null || die "can Docker Desktop (https://docker.com)"
docker info >/dev/null 2>&1 || die "Docker chua chay. Mo Docker Desktop roi chay lai."

compose() { docker compose -f "$COMPOSE_FILE" --env-file "$ENV_FILE" --profile apps "$@"; }

env_get() { grep -E "^$1=" "$ENV_FILE" | tail -n1 | cut -d= -f2- || true; }
env_set() { # $1 name, $2 value (replaces or appends)
  local tmp; tmp="$(mktemp)"
  grep -v -E "^$1=" "$ENV_FILE" >"$tmp" || true
  printf '%s=%s\n' "$1" "$2" >>"$tmp"
  cat "$tmp" >"$ENV_FILE"; rm -f "$tmp"
}

prepare_env() {
  if [ ! -f "$ENV_FILE" ]; then
    cp deploy/docker/.env.example "$ENV_FILE"
    say "tao $ENV_FILE tu .env.example"
  fi
  # Values older .env.example files shipped that now break the stack (Vite-era web port, API on :8080).
  if [ "$(env_get WEB_PORT)" = "5173" ]; then env_set WEB_PORT 3000; say "WEB_PORT 5173 -> 3000 (gia tri cu)"; fi
  [ -n "$(env_get API_PORT)" ] || env_set API_PORT 8090
  [ -n "$(env_get JWT_SECRET)" ] || { env_set JWT_SECRET "$(openssl rand -base64 48 | tr -d '\n=+/')"; say "da sinh JWT_SECRET"; }
  [ -n "$(env_get AI_KEYS_KEK)" ] || { env_set AI_KEYS_KEK "$(openssl rand -base64 32)"; say "da sinh AI_KEYS_KEK"; }
  [ -n "$(env_get MEET_BOT_SERVICE_TOKEN)" ] || { env_set MEET_BOT_SERVICE_TOKEN "$(openssl rand -hex 24)"; say "da sinh MEET_BOT_SERVICE_TOKEN"; }
  if [ -z "$(env_get OPENAI_API_KEY)" ]; then
    warn "OPENAI_API_KEY trong $ENV_FILE dang trong: WarpBot/pill se KHONG co transcript va goi y."
    warn "Dien key vao $ENV_FILE roi chay lai: scripts/stack.sh up"
  fi
}

# Something else on a host port = the container fails to start, or worse, the app talks to the wrong server.
# Prints the non-Docker processes listening on TCP port $1 (empty = free or held by our own stack).
port_holder() {
  # lsof exits 1 when nothing listens (the normal case on a clean machine); with pipefail that
  # would abort the whole script silently, so the pipeline must not fail.
  local who
  who="$(lsof -nP -iTCP:"$1" -sTCP:LISTEN 2>/dev/null | awk 'NR>1{print $1}' | sort -u | tr '\n' ' ' || true)"
  case "$who" in ""|*com.docke*|*docker*|*vpnkit*) ;; *) printf '%s' "$who" ;; esac
}
# Next port from $1 that nothing outside Docker holds and that is not in $TAKEN (already given out).
free_port() {
  local p="$1"
  while [ -n "$(port_holder "$p")" ] || [[ " $TAKEN " == *" $p "* ]]; do p=$((p + 1)); done
  printf '%s' "$p"
}

check_ports() {
  command -v lsof >/dev/null || return 0
  local p who var new bad=0
  TAKEN="$(for var in POSTGRES_PORT REDIS_PORT QDRANT_HTTP_PORT QDRANT_GRPC_PORT API_PORT WEB_PORT; do env_get "$var"; done | tr '\n' ' ') 7880 7881"
  # Infra ports are only host conveniences (containers talk by service name), so a local
  # Postgres/Redis/Qdrant from Homebrew just moves ours to the next free port.
  for var in POSTGRES_PORT REDIS_PORT QDRANT_HTTP_PORT QDRANT_GRPC_PORT; do
    p="$(env_get "$var")"; [ -n "$p" ] || continue
    who="$(port_holder "$p")"; [ -n "$who" ] || continue
    new="$(free_port "$((p + 1))")"
    env_set "$var" "$new"; TAKEN="$TAKEN $new"; warn "cong $p ($var) dang bi $who giu -> dung $new"
  done
  # These the app and the browser connect to directly: moving them silently would break things.
  for p in "$(env_get API_PORT)" "$(env_get WEB_PORT)" 7880 7881; do
    [ -n "$p" ] || continue
    who="$(port_holder "$p")"
    [ -z "$who" ] || { warn "cong $p dang bi chiem boi: $who"; bad=1; }
  done
  [ "$bad" = 0 ] || die "tat chuong trinh tren hoac doi cong trong $ENV_FILE (API_PORT, WEB_PORT; LiveKit can 7880/7881)"
}

wait_api() {
  local port url i; port="$(env_get API_PORT)"; url="http://localhost:${port:-8090}/health"
  say "doi API tai $url"
  for i in $(seq 1 90); do
    curl -fsS "$url" >/dev/null 2>&1 && return 0
    sleep 2
  done
  die "API khong len sau 3 phut. Xem: scripts/stack.sh logs api migrator"
}

# A fresh database has no users, so testers hit "invalid email or password" on the first login.
# Create the fixed demo accounts once (skipped when demo-host can already log in). SKIP_DEMO_SEED=1 to opt out.
DEMO_HOST_EMAIL=demo-host@example.com
DEMO_GUEST_EMAIL=demo-guest@example.com
DEMO_PASSWORD='Demo!Pass123'
seed_demo() {
  [ "${SKIP_DEMO_SEED:-}" != 1 ] || return 0
  local api code log
  api="http://localhost:$(env_get API_PORT)"
  code="$(curl -s -o /dev/null -w '%{http_code}' -m 10 -X POST -H 'content-type: application/json' \
    --data "{\"email\":\"$DEMO_HOST_EMAIL\",\"password\":\"$DEMO_PASSWORD\"}" "$api/api/v1/auth/login" || true)"
  if [ "$code" = 200 ]; then DEMO_READY=1; return 0; fi
  say "tao tai khoan demo ($DEMO_HOST_EMAIL, $DEMO_GUEST_EMAIL)"
  log="$(mktemp)"
  if command -v jq >/dev/null && command -v curl >/dev/null; then
    API_URL="$api" REDIS_URL="redis://localhost:$(env_get REDIS_PORT)" DEMO_HOST_EMAIL="$DEMO_HOST_EMAIL" \
      DEMO_GUEST_EMAIL="$DEMO_GUEST_EMAIL" DEMO_PASSWORD="$DEMO_PASSWORD" bash scripts/demo-seed.sh >"$log" 2>&1
  else
    # No jq on a clean Mac or in Git Bash on Windows: run the seed in a throwaway container on the
    # stack's network (script piped on stdin, so no volume paths to translate on Windows).
    local net
    net="$(docker inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}' "$(compose ps -q api)" | awk '{print $1}')"
    docker run --rm -i --network "$net" -e API_URL=http://api:8080 -e REDIS_URL=redis://redis:6379 \
      -e DEMO_HOST_EMAIL="$DEMO_HOST_EMAIL" -e DEMO_GUEST_EMAIL="$DEMO_GUEST_EMAIL" -e DEMO_PASSWORD="$DEMO_PASSWORD" \
      alpine:3.20 sh -c 'apk add -q --no-cache bash curl jq redis >/dev/null && bash -s' <scripts/demo-seed.sh >"$log" 2>&1
  fi
  if [ "$?" = 0 ]; then
    DEMO_READY=1
  else
    warn "tao tai khoan demo that bai (van dung duoc 'Create account' trong app):"; tail -n 5 "$log" >&2
  fi
  rm -f "$log"
}

# Post-start check of everything the pill needs, so a tester sees the broken piece instead of a
# silent pill: every app container running (not restart-looping), the web UI and LiveKit answering,
# and the OpenAI key accepted (only the HTTP status is checked; the key is never printed or put on argv).
# A valid key is not enough: the project may not be allowed the models WarpTalk uses (404), or the
# account may have no credit (only a real call shows insufficient_quota). Sets bad=1 in doctor.
openai_usable() {
  local key="$1" base="$2" m code
  for m in "$(env_get OPENAI_STT_MODEL | grep . || echo gpt-live-transcribe)" gpt-5.4-nano gpt-4.1 gpt-4o-mini; do
    code="$(printf 'header = "Authorization: Bearer %s"\n' "$key" | curl -s -o /dev/null -w '%{http_code}' -m 10 -K - "$base/models/$m" || true)"
    case "$code" in
      200) ;;
      403|404) warn "key khong dung duoc model $m (HTTP $code): vao platform.openai.com/settings > Limits, cho phep model nay (hoac verify organization)"; bad=1 ;;
      *) warn "khong kiem tra duoc model $m (HTTP $code)" ;;
    esac
  done
  # One 1-token completion (~0.00001 USD) to catch an empty balance before the tester opens the pill.
  code="$(printf 'header = "Authorization: Bearer %s"\nheader = "Content-Type: application/json"\n' "$key" \
    | curl -s -o /dev/null -w '%{http_code}' -m 20 -K - -d '{"model":"gpt-4o-mini","max_tokens":1,"messages":[{"role":"user","content":"hi"}]}' "$base/chat/completions" || true)"
  case "$code" in
    200) ;;
    429) warn "OpenAI tra 429 khi goi thu: tai khoan het credit/quota. Nap tai platform.openai.com/settings/organization/billing"; bad=1 ;;
    *) warn "goi thu OpenAI tra HTTP $code" ;;
  esac
}

doctor() {
  local bad=0 svc id st restarts code key base
  for svc in postgres redis qdrant livekit api worker web pipeline; do
    id="$(compose ps -a -q "$svc" 2>/dev/null | head -n1 || true)"
    if [ -z "$id" ]; then warn "$svc: chua tao container"; bad=1; continue; fi
    st="$(docker inspect -f '{{.State.Status}}' "$id" 2>/dev/null || echo unknown)"
    restarts="$(docker inspect -f '{{.RestartCount}}' "$id" 2>/dev/null || echo 0)"
    if [ "$st" != running ] || [ "${restarts:-0}" -gt 2 ]; then
      warn "$svc: $st (khoi dong lai $restarts lan). Log cuoi:"
      # A container that never started (e.g. "port is already allocated") has no logs, only State.Error.
      docker inspect -f '{{.State.Error}}' "$id" 2>/dev/null | grep . | sed 's/^/     docker: /' >&2 || true
      compose logs --no-color --tail=15 "$svc" 2>&1 | sed 's/^/     /' >&2 || true
      bad=1
    fi
  done
  code="$(curl -s -o /dev/null -w '%{http_code}' -m 5 "http://localhost:$(env_get WEB_PORT)/" || true)"
  case "$code" in 2*|3*) ;; *) warn "web http://localhost:$(env_get WEB_PORT) tra $code"; bad=1 ;; esac
  curl -s -o /dev/null -m 5 "http://localhost:7880/" || { warn "LiveKit localhost:7880 khong tra loi"; bad=1; }
  # The API signs LiveKit tokens and calls LiveKit with LIVEKIT_API_KEY/SECRET; they must be a pair from
  # livekit.yaml "keys:", otherwise every capture start fails with 503 "media server unavailable".
  local lk_key lk_secret
  lk_key="$(env_get LIVEKIT_API_KEY)"; lk_secret="$(env_get LIVEKIT_API_SECRET)"
  if [ -z "$lk_key" ] || [ -z "$lk_secret" ]; then
    warn "LIVEKIT_API_KEY/LIVEKIT_API_SECRET trong $ENV_FILE dang trong: dat lai devkey/secret (xem .env.example) roi: scripts/stack.sh up"; bad=1
  elif ! grep -qxF "  $lk_key: $lk_secret" deploy/docker/livekit.yaml; then
    warn "LIVEKIT_API_KEY/SECRET trong $ENV_FILE khong khop 'keys:' trong deploy/docker/livekit.yaml: sua lai roi: scripts/stack.sh up"; bad=1
  fi
  unset lk_secret
  # Recent API -> LiveKit failures carry the real cause (DNS, connection refused, 401...).
  local lk_fail
  lk_fail="$(compose logs --no-color --since 2h api 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep -F 'livekit call failed' | tail -n 3 || true)"
  if [ -n "$lk_fail" ]; then
    warn "API khong goi duoc LiveKit (pill bao 'media server unavailable'). Loi gan nhat:"
    printf '%s\n' "$lk_fail" | cut -c1-400 | sed 's/^/     /' >&2
    warn "  thu: scripts/stack.sh up  (khoi dong lai livekit + api); neu van loi gui cac dong tren cho dev"
    bad=1
  fi
  curl -fs -o /dev/null -m 5 "http://localhost:$(env_get API_PORT)/health" || { warn "API http://localhost:$(env_get API_PORT)/health khong tra loi: xem log: scripts/stack.sh logs api"; bad=1; }
  # The macOS app defaults to http://localhost:8090; another port needs the app's Settings > Backend URL changed too.
  [ "$(env_get API_PORT)" = 8090 ] || warn "API_PORT=$(env_get API_PORT) (khong phai 8090): mo WarpTalk.app > Settings, doi Backend URL thanh http://localhost:$(env_get API_PORT)"
  key="$(env_get OPENAI_API_KEY)"
  if [ -z "$key" ]; then
    warn "OPENAI_API_KEY trong: pill/WarpBot se KHONG co transcript. Chay lai scripts/warptalk-setup.sh de nhap key."
    bad=1
  elif [ "${DOCTOR_SKIP_OPENAI:-}" != 1 ]; then
    base="$(env_get OPENAI_BASE_URL | grep . || echo https://api.openai.com/v1)"
    code="$(printf 'header = "Authorization: Bearer %s"\n' "$key" | curl -s -o /dev/null -w '%{http_code}' -m 10 -K - "${base%/}/models" || true)"
    case "$code" in
      200) [ "$base" = https://api.openai.com/v1 ] && openai_usable "$key" "$base" || true ;;
      401) warn "OpenAI tu choi key (401): sai/het han. Sua OPENAI_API_KEY trong $ENV_FILE roi: scripts/stack.sh up"; bad=1 ;;
      429) warn "OpenAI tra 429: het quota/credit. Nap them tai platform.openai.com/settings/billing"; bad=1 ;;
      000) warn "khong ket noi duoc ${base%/} (mang/proxy?)"; bad=1 ;;
      *) warn "OpenAI tra HTTP $code khi kiem tra key"; bad=1 ;;
    esac
  fi
  unset key
  # The app logs every capture failure ("[WarpTalk] ... failed: CODE message"): show the recent ones, so a
  # "Capture error" on the tester's Mac has a reason to report.
  if [ "$(uname -s)" = Darwin ]; then
    local fails
    fails="$(/usr/bin/log show --last 2h --style compact --predicate 'process == "WarpTalk" AND eventMessage CONTAINS "[WarpTalk]" AND eventMessage CONTAINS "failed"' 2>/dev/null | grep -F '[WarpTalk]' | tail -n 5 || true)"
    if [ -n "$fails" ]; then
      warn "WarpTalk.app bao loi capture trong 2 gio qua (gui cac dong nay cho dev):"
      printf '%s\n' "$fails" | sed 's/^/     /' >&2
      # 403 NOT_CAPTURER: the API refused the stand-in token. Servers before the fix locked the capturer
      # out of its own meeting once a failed capture had reported "no audio" for 45 s (lease stale).
      if printf '%s' "$fails" | grep -qF NOT_CAPTURER; then
        warn "NOT_CAPTURER = server khong cho may nay phat audio cuoc hop (403). Cach sua:"
        warn "  1) cap nhat server: cd ~/WarpTalk && git pull && bash scripts/stack.sh up  (ban cu khoa capturer sau 1 lan capture loi)"
        warn "  2) trong cuoc hop bam play (app tu 'take over' roi thu lai 1 lan)"
        warn "  3) neu van loi: tat capture o may/tai khoan khac dang mo cung cuoc hop, hoac ket thuc cuoc hop va tao cuoc moi"
      fi
    fi
  fi
  if [ "$bad" = 0 ]; then say "doctor: tat ca dich vu OK, OpenAI key hop le"; else warn "doctor: co loi o tren, pill se khong nghe/dich duoc cho toi khi sua"; fi
  return "$bad"
}

# Prebuilt multi-arch images from CI (ghcr.io, private): log in with a read-only token, then pull.
# Returns 1 (=> build locally) when asked to build, when there is no token, or when the pull fails.
APP_SERVICES="migrator api worker web pipeline"
pull_images() {
  if [ "${STACK_BUILD:-0}" = 1 ]; then return 1; fi
  local token
  token="$(env_get GHCR_TOKEN)"
  # Images are private: without a token there is nothing to pull, build from this checkout.
  [ -n "$token" ] || return 1
  if [ -n "$token" ]; then
    if ! printf '%s' "$token" | docker login ghcr.io -u "$(env_get GHCR_USER | grep . || echo warptalk)" --password-stdin >/dev/null 2>&1; then
      warn "GHCR_TOKEN bi tu choi (het han/sai?): sua trong $ENV_FILE. Tam thoi build tai may."
      return 1
    fi
  fi
  say "tai image dung san (tag $(env_get WARPTALK_TAG | grep . || echo latest))"
  # shellcheck disable=SC2086
  if ! compose pull -q $APP_SERVICES; then
    warn "khong tai duoc image (chua co token hoac chua duoc cap quyen): build tai may."
    return 1
  fi
}

case "$CMD" in
  up)
    prepare_env
    # Ports held by our own running stack are fine; only check on a cold start.
    [ -n "$(compose ps --status running -q api 2>/dev/null || true)" ] || check_ports
    if [ "${1:-}" = "--build" ]; then STACK_BUILD=1; shift; fi
    if pull_images; then
      say "chay stack"
      compose up -d --no-build "$@"
    else
      say "build + chay stack (lan dau mat 20-40 phut: build Rust + pipeline LiveKit)"
      compose up -d --build "$@"
    fi
    wait_api
    DEMO_READY=0
    seed_demo
    doctor || true
    cat <<EOF

WarpTalk dang chay:
  API     : http://localhost:$(env_get API_PORT)   (app macOS: Settings > Backend URL = gia tri nay)
  Web     : http://localhost:$(env_get WEB_PORT)
  LiveKit : ws://localhost:7880
Dung lai : scripts/stack.sh down     Log: scripts/stack.sh logs api pipeline
EOF
    [ "$DEMO_READY" != 1 ] || cat <<EOF
Tai khoan demo (mat khau $DEMO_PASSWORD):
  Host  : $DEMO_HOST_EMAIL
  Guest : $DEMO_GUEST_EMAIL
EOF
    ;;
  down)   compose down "$@" ;;
  logs)   compose logs -f --tail=200 "$@" ;;
  status) compose ps ;;
  doctor) prepare_env; doctor || exit 1 ;;
  *) sed -n '2,13p' "$0"; exit 2 ;;
esac
