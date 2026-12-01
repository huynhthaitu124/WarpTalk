#!/bin/bash
# WarpTalk tester setup: one file, no GitHub account needed. Download it from the release page and run:
#   bash warptalk-setup.sh        (macOS Terminal, or Git Bash on Windows; re-run any time to update)
# It installs/updates the repo in ~/WarpTalk, asks once for YOUR OpenAI API key (kept only in
# ~/WarpTalk/deploy/docker/.env), builds the images (first run 20-40 min), starts the stack,
# seeds the demo accounts and (macOS) installs the latest WarpTalk.app.
# Non-interactive: OPENAI_API_KEY=sk-... bash warptalk-setup.sh
set -euo pipefail
WT_REPO=https://github.com/huynhthaitu124/WarpTalk.git
WT_RELEASE_API=https://api.github.com/repos/huynhthaitu124/WarpTalk/releases/latest
DIR="${WARPTALK_DIR:-$HOME/WarpTalk}"
say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m!!\033[0m %s\n' "$*" >&2; }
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
env_get() { grep -E "^$1=" "$ENV_FILE" | tail -n1 | cut -d= -f2- || true; }
setenv() { # $1 name, $2 value: replace or append, value never printed
  local tmp; tmp="$(mktemp)"
  awk -v k="$1" -v v="$2" 'BEGIN{d=0} $0 ~ "^"k"=" {print k"="v; d=1; next} {print} END{if(!d) print k"="v}' "$ENV_FILE" >"$tmp"
  cat "$tmp" >"$ENV_FILE"; rm -f "$tmp"
}

# The tester's own OpenAI key (transcripts, translation, suggestions are billed to it). Asked once;
# later runs keep the saved one. Typed input is hidden.
# HTTP status of GET /models with key $1 (never on argv: the header goes to curl on stdin).
key_status() { printf 'header = "Authorization: Bearer %s"\n' "$1" | curl -s -o /dev/null -w '%{http_code}' -m 10 -K - https://api.openai.com/v1/models || true; }
key="${OPENAI_API_KEY:-}"
saved="$(env_get OPENAI_API_KEY)"
# A saved key that OpenAI now rejects (revoked, typo) is asked again instead of failing silently later.
if [ -z "$key" ] && [ -n "$saved" ] && [ "$(key_status "$saved")" = 401 ]; then
  warn "OpenAI key da luu bi tu choi (401): nhap key moi"; saved=""
fi
if [ -z "$key" ] && [ -z "$saved" ] && [ -r /dev/tty ]; then
  for _ in 1 2 3; do
    printf 'Nhap OpenAI API key cua ban (sk-..., lay tai https://platform.openai.com/api-keys; Enter de bo qua): ' >/dev/tty
    IFS= read -rs key </dev/tty || key=""
    printf '\n' >/dev/tty
    key="$(printf '%s' "$key" | tr -d '[:space:]')"
    [ -n "$key" ] || break
    case "$(key_status "$key")" in
      200) say "OpenAI key hop le"; break ;;
      401) warn "OpenAI tu choi key nay (401): kiem tra lai (copy thieu ky tu?)"; key="" ;;
      429) warn "key dung nhung tai khoan het quota/credit (429): nap tai platform.openai.com/settings/billing"; break ;;
      *) warn "khong kiem tra duoc key (mang?): van luu"; break ;;
    esac
  done
fi
unset saved
[ -n "$key" ] || [ -n "$(env_get OPENAI_API_KEY)" ] || warn "chua co OpenAI key: WarpBot/pill se KHONG co transcript/goi y. Chay lai script de nhap."
key="$(printf '%s' "$key" | tr -d '[:space:]')"
if [ -n "$key" ]; then
  case "$key" in sk-*) ;; *) warn "key khong bat dau bang sk-: van luu, kiem tra lai neu khong co transcript" ;; esac
  setenv OPENAI_API_KEY "$key"
  say "da luu OpenAI key vao $DIR/$ENV_FILE"
fi
unset key

# The Rust build needs RAM: Docker Desktop below ~6 GB tends to kill rustc (Settings > Resources).
mem="$(docker info --format '{{.MemTotal}}' 2>/dev/null || echo 0)"
if [ "${mem:-0}" -lt 6000000000 ] 2>/dev/null; then
  warn "Docker Desktop chi co $((mem / 1048576)) MB RAM: nen tang len 8 GB (Settings > Resources) neu build bi loi"
fi
say "build + chay stack (lan dau 20-40 phut, cac lan sau nhanh)"
bash scripts/stack.sh up </dev/null

if [ "$OS" = Darwin ]; then
  url="$(curl -fsSL "$WT_RELEASE_API" | grep -o '"browser_download_url": *"[^"]*-macos\.zip"' | head -n1 | sed 's/.*"\(https[^"]*\)"$/\1/' || true)"
  want="$(printf '%s' "$url" | sed -n 's/.*WarpTalk-\(.*\)-macos\.zip$/\1/p')"
  have="$(defaults read /Applications/WarpTalk.app/Contents/Info CFBundleShortVersionString 2>/dev/null || true)"
  if [ -z "$url" ]; then
    warn "khong tim thay ban app macOS moi nhat, bo qua buoc cai app"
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
