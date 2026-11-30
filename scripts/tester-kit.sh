#!/bin/bash
# For the project owner: writes ONE self-contained setup script for testers, with the read-only GHCR
# token and the OpenAI key baked in. Send that file privately (it holds secrets, never commit it).
#
#   scripts/tester-kit.sh                 # -> dist/warptalk-setup.sh
#   scripts/tester-kit.sh path/out.sh
#
# Values come from the environment or deploy/docker/.env:
#   GHCR_TOKEN      GitHub token with ONLY read:packages (github.com/settings/tokens -> classic token).
#                   Never your gh login token: anyone holding the file could push to your repos.
#   OPENAI_API_KEY  key the testers' stack uses for transcripts/suggestions (optional, bill goes to you).
#
# The tester then runs:   bash warptalk-setup.sh   (macOS Terminal, or Git Bash on Windows)
# It installs/updates the repo in ~/WarpTalk, writes .env, pulls the prebuilt images, starts the stack,
# seeds the demo accounts and (macOS) installs the latest WarpTalk.app. Re-run it to update.
set -euo pipefail
cd "$(dirname "$0")/.."

OUT="${1:-dist/warptalk-setup.sh}"
ENV_FILE=deploy/docker/.env
from_env() { local v="${!1:-}"; [ -n "$v" ] || v="$(grep -E "^$1=" "$ENV_FILE" 2>/dev/null | tail -n1 | cut -d= -f2- || true)"; printf '%s' "$v"; }

GHCR_TOKEN="$(from_env GHCR_TOKEN)"
OPENAI_API_KEY="$(from_env OPENAI_API_KEY)"
if [ -z "$GHCR_TOKEN" ]; then
  echo "Thieu GHCR_TOKEN (token chi co quyen read:packages). Tao o https://github.com/settings/tokens" >&2
  echo "roi chay: GHCR_TOKEN=... scripts/tester-kit.sh   (hoac them GHCR_TOKEN= vao $ENV_FILE)" >&2
  exit 1
fi
[ -n "$OPENAI_API_KEY" ] || echo "!! OPENAI_API_KEY trong: tester se khong co transcript/goi y" >&2

mkdir -p "$(dirname "$OUT")"
umask 077
{
  echo '#!/bin/bash'
  echo '# WarpTalk tester setup. Run:  bash warptalk-setup.sh   (re-run any time to update)'
  echo '# Contains private access tokens: do not share or upload this file.'
  printf 'WT_GHCR_TOKEN=%q\n' "$GHCR_TOKEN"
  printf 'WT_OPENAI_API_KEY=%q\n' "$OPENAI_API_KEY"
  cat <<'BODY'
set -euo pipefail
WT_REPO=https://github.com/huynhthaitu124/WarpTalk.git
WT_RELEASE_API=https://api.github.com/repos/huynhthaitu124/WarpTalk/releases/latest
DIR="${WARPTALK_DIR:-$HOME/WarpTalk}"
say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
die() { printf '\033[1;31mLOI:\033[0m %s\n' "$*" >&2; exit 1; }
OS="$(uname -s)"

command -v git >/dev/null || die "can git (macOS: xcode-select --install, Windows: https://git-scm.com/download/win)"
command -v docker >/dev/null || die "can Docker Desktop: https://www.docker.com/products/docker-desktop/ (cai xong mo no 1 lan roi chay lai)"
if ! docker info >/dev/null 2>&1; then
  say "mo Docker Desktop"
  case "$OS" in
    Darwin) open -a Docker || true ;;
    MINGW*|MSYS*|CYGWIN*) ("/c/Program Files/Docker/Docker/Docker Desktop.exe" >/dev/null 2>&1 &) || true ;;
  esac
  for _ in $(seq 1 90); do docker info >/dev/null 2>&1 && break; sleep 2; done
  docker info >/dev/null 2>&1 || die "Docker chua chay: mo Docker Desktop, doi no bao Running, roi chay lai script"
fi

if [ -d "$DIR/.git" ]; then
  say "cap nhat code ($DIR)"
  git -C "$DIR" pull --ff-only -q || die "khong pull duoc $DIR (co sua file trong do?). Xoa thu muc do roi chay lai."
else
  say "tai code ve $DIR"
  git -c core.autocrlf=false clone -q --depth 1 "$WT_REPO" "$DIR"
fi
cd "$DIR"

ENV_FILE=deploy/docker/.env
[ -f "$ENV_FILE" ] || cp deploy/docker/.env.example "$ENV_FILE"
setenv() { # $1 name, $2 value: replace or append, value never printed
  local tmp; tmp="$(mktemp)"
  awk -v k="$1" -v v="$2" 'BEGIN{d=0} $0 ~ "^"k"=" {print k"="v; d=1; next} {print} END{if(!d) print k"="v}' "$ENV_FILE" >"$tmp"
  cat "$tmp" >"$ENV_FILE"; rm -f "$tmp"
}
setenv GHCR_TOKEN "$WT_GHCR_TOKEN"
[ -z "$WT_OPENAI_API_KEY" ] || setenv OPENAI_API_KEY "$WT_OPENAI_API_KEY"

bash scripts/stack.sh up </dev/null

if [ "$OS" = Darwin ]; then
  url="$(curl -fsSL "$WT_RELEASE_API" | grep -o '"browser_download_url": *"[^"]*-macos\.zip"' | head -n1 | sed 's/.*"\(https[^"]*\)"$/\1/' || true)"
  want="$(printf '%s' "$url" | sed -n 's/.*WarpTalk-\(.*\)-macos\.zip$/\1/p')"
  have="$(defaults read /Applications/WarpTalk.app/Contents/Info CFBundleShortVersionString 2>/dev/null || true)"
  if [ -z "$url" ]; then
    printf '!! khong tim thay ban app macOS moi nhat, bo qua buoc cai app\n' >&2
  elif [ "$have" = "$want" ]; then
    say "WarpTalk.app $have da la ban moi nhat"
  else
    say "cai WarpTalk.app $want"
    bash scripts/install-macos.sh "$url"
  fi
else
  say "Windows: chua co app desktop, dung ban web: http://localhost:3000"
fi
say "xong. Chay lai file nay bat cu luc nao de cap nhat."
BODY
} >"$OUT"
chmod 700 "$OUT"
echo "Da tao $OUT  -> gui rieng cho tester (chua token, khong commit/khong dang len)."
