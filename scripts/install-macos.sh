#!/bin/bash
# Installs WarpTalk.app into /Applications so it opens with no Gatekeeper prompt.
#   Usage: bash install-macos.sh <zip-or-dmg URL | local path>
#   e.g.   curl -fsSL <host>/install-macos.sh | bash -s -- <host>/WarpTalk-0.2.5-macos.zip
# Why: the app is ad-hoc signed (not notarized), so a copy downloaded by a browser is quarantined
# and blocked. curl does not set the quarantine flag, and we clear it anyway for local files.
set -euo pipefail

SRC="${1:-}"
if [ -z "$SRC" ]; then echo "usage: $0 <WarpTalk zip/dmg URL or path>" >&2; exit 2; fi

TMP="$(mktemp -d)"
trap 'hdiutil detach -quiet "$TMP/mnt" 2>/dev/null || true; rm -rf "$TMP"' EXIT

case "$SRC" in
  http://*|https://*) echo "Downloading $SRC"; curl -fL --progress-bar -o "$TMP/pkg" "$SRC" ;;
  *) cp "$SRC" "$TMP/pkg" ;;
esac

if [[ "$SRC" == *.dmg ]]; then
  mkdir "$TMP/mnt"
  hdiutil attach -quiet -nobrowse -readonly -mountpoint "$TMP/mnt" "$TMP/pkg"
  APP_SRC="$TMP/mnt/WarpTalk.app"
else
  ditto -x -k "$TMP/pkg" "$TMP/x"
  APP_SRC="$TMP/x/WarpTalk.app"
fi
[ -d "$APP_SRC" ] || { echo "WarpTalk.app not found in package" >&2; exit 1; }

pkill -x WarpTalk 2>/dev/null || true
DEST="/Applications/WarpTalk.app"
# One copy only: older copies elsewhere (Downloads, Desktop...) confuse macOS permissions and Spotlight.
# Moved to the Trash (recoverable), never deleted; dev build folders are left alone.
BUNDLE_ID_NEW="$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$APP_SRC/Contents/Info.plist" 2>/dev/null || true)"
if [ -n "$BUNDLE_ID_NEW" ]; then
  mdfind "kMDItemCFBundleIdentifier == '$BUNDLE_ID_NEW'" 2>/dev/null | while IFS= read -r dup; do
    case "$dup" in "$DEST"|*/Build/Products/*|*/build/dist/*|*/DerivedData/*|*/.Trash/*|"$TMP"/*) continue ;; esac
    [ -d "$dup" ] || continue
    if mv "$dup" "$HOME/.Trash/$(basename "$dup" .app) $(date +%s).app" 2>/dev/null; then
      echo "Moved duplicate copy to the Trash: $dup"
    fi
  done
fi
# macOS ties permission grants to the app's designated requirement: a cdhash for ad-hoc builds (<= 0.2.16, changes
# every build), the bundle id + signing certificate for builds signed by `make release` since in-app updates (stable).
reqs() { codesign -d -r- "$1" 2>&1 | sed -n 's/^designated => //p' || true; }
OLD_REQ=""; [ -d "$DEST" ] && OLD_REQ="$(reqs "$DEST")"
SUDO=""; [ -w /Applications ] || SUDO="sudo"
$SUDO rm -rf "$DEST"
$SUDO ditto "$APP_SRC" "$DEST"
$SUDO xattr -dr com.apple.quarantine "$DEST" 2>/dev/null || true

# When the designated requirement changed (ad-hoc build, or the first stably-signed build), the old grants still
# show as ON in System Settings but no longer apply, so capture silently gets no audio and the pill never hears the
# meeting. Clear them so macOS asks again on first use. Same requirement = grants still valid, keep them.
BUNDLE_ID="$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$DEST/Contents/Info.plist" 2>/dev/null || true)"
NEW_REQ="$(reqs "$DEST")"
if [ -n "$BUNDLE_ID" ] && [ "$OLD_REQ" != "$NEW_REQ" ]; then
  for svc in Microphone AudioCapture ScreenCapture AppleEvents; do
    tccutil reset "$svc" "$BUNDLE_ID" >/dev/null 2>&1 || true
  done
  echo "Permissions reset for the new build: macOS will ask again for Microphone / System Audio Recording when you start WarpTalk."
fi

echo "Installed $(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$DEST/Contents/Info.plist") to $DEST"
open "$DEST"
