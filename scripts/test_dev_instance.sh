#!/usr/bin/env bash
# Test with temporary plists, fake process rows and no real Hub or app.
set -euo pipefail
script="$(cd "$(dirname "$0")" && pwd)/dev-instance.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export HOME="$tmp/home" BLAZAR_DEV_HOME="$tmp/dev home"

fail() { echo "FAIL: $*" >&2; exit 1; }
for name in '' default DEFAULT DeFaUlT . '..' ../prod dev/a 'a.b' 'a b' '-/test'; do
  code=0
  BLAZAR_DEV_PROFILE="$name" bash "$script" url >/dev/null 2>&1 || code=$?
  [ "$code" = 2 ] || fail "accepted invalid profile '$name'"
done

# Only load definitions. Exercise the same plist mutation as the signing step.
sed '/^case "${1:-status}" in/,$d' "$script" > "$tmp/functions.sh"
export BLAZAR_DEV_PROFILE=perf_2-test
source "$tmp/functions.sh"
DEV="$tmp/fixture"
BIN="$tmp/fixture [dev]/binary"
mkdir -p "$DEV/Contents" "$DATA"
plist="$DEV/Contents/Info.plist"
plutil -create xml1 "$plist"
plutil -insert CFBundleIdentifier -string ai.blazar.desktop "$plist"
plutil -insert CFBundleDocumentTypes -array "$plist"
if check_dev_bundle 2>/dev/null; then fail "accepted production bundle"; fi
configure_dev_plist "$plist"
check_dev_bundle
[ "$(plutil -extract LSEnvironment.BLAZAR_MESH_DISCOVERY raw -o - "$plist")" = 0 ]
if plutil -type CFBundleDocumentTypes "$plist" >/dev/null 2>&1; then fail "document types retained"; fi
if PROFILE=other check_dev_bundle 2>/dev/null; then fail "accepted another profile"; fi
if DEV_HOME="$tmp/other" check_dev_bundle 2>/dev/null; then fail "accepted another home"; fi

ps() {
  printf '  51 %s\n  52 %s\n  53 %s\n  54 %s\n' \
    "/Applications/Blazar.app/Contents/MacOS/blazar-desktop" \
    "$BIN-helper" "$BIN" "$tmp/fixture d/binary"
}
[ "$(dev_pids)" = 53 ] || fail "wrong process match"
printf '12345\n' > "$DATA/hub.port"
printf '%s\n' '{"url":"http://127.0.0.1:12345","token":"fixture"}' > "$DATA/hub.session"
curl() { echo called >> "$tmp/requests"; }
lsof() { [[ "$*" == *"-p 53 -iTCP@127.0.0.1:12345 "* && "$owner" == yes ]]; }
owner=no
if hub_api "$DATA/hub.session" POST /api/dev/ui 2>/dev/null; then fail "accepted another listener"; fi
owner=yes
printf '12346\n' > "$DATA/hub.port"
if hub_api "$DATA/hub.session" POST /api/dev/ui 2>/dev/null; then fail "accepted stale session"; fi
[ ! -f "$tmp/requests" ] || fail "contacted another Hub"
printf '12345\n' > "$DATA/hub.port"
hub_api "$DATA/hub.session" POST /api/dev/ui
[ "$(cat "$tmp/requests")" = called ] || fail "rejected own Hub"
echo "PASS: dev profile, Finder launch environment, process and Hub isolation"
