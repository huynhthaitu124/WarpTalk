#!/bin/bash
# Writes a one-item Sparkle appcast for a release zip (called by `make release`).
#   Usage: make-appcast.sh <zip> <short version> <build number> <download URL> <out appcast.xml>
# The EdDSA signature comes from Sparkle's sign_update, which reads the private key from the login keychain
# (created once with `make update-keys`). Env: SPARKLE_BIN (dir with sign_update), RELEASE_NOTES_URL (optional).
set -euo pipefail
ZIP="$1"; VERSION="$2"; BUILD_NO="$3"; URL="$4"; OUT="$5"
SIGN_UPDATE="${SPARKLE_BIN:?SPARKLE_BIN not set}/sign_update"
[ -x "$SIGN_UPDATE" ] || { echo "sign_update not found at $SIGN_UPDATE (run xcodebuild -resolvePackageDependencies)" >&2; exit 1; }

# -> sparkle:edSignature="..." length="..."
SIG_ATTRS="$("$SIGN_UPDATE" "$ZIP")"
case "$SIG_ATTRS" in *edSignature=*) ;; *) echo "sign_update failed: $SIG_ATTRS" >&2; exit 1 ;; esac
MIN_OS="$(/usr/libexec/PlistBuddy -c 'Print LSMinimumSystemVersion' "$(dirname "$0")/../Resources/Info.plist" 2>/dev/null || echo 14.2)"
NOTES_TAG=""
[ -n "${RELEASE_NOTES_URL:-}" ] && NOTES_TAG="      <sparkle:fullReleaseNotesLink>${RELEASE_NOTES_URL}</sparkle:fullReleaseNotesLink>"

cat > "$OUT" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle">
  <channel>
    <title>WarpTalk</title>
    <item>
      <title>WarpTalk ${VERSION}</title>
      <pubDate>$(LC_ALL=C date -u '+%a, %d %b %Y %H:%M:%S +0000')</pubDate>
      <sparkle:version>${BUILD_NO}</sparkle:version>
      <sparkle:shortVersionString>${VERSION}</sparkle:shortVersionString>
      <sparkle:minimumSystemVersion>${MIN_OS}</sparkle:minimumSystemVersion>
${NOTES_TAG}
      <enclosure url="${URL}" type="application/octet-stream" ${SIG_ATTRS} />
    </item>
  </channel>
</rss>
EOF
echo "Appcast: $OUT (version ${VERSION}, build ${BUILD_NO})"
