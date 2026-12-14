#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# --no-launch installs synchronously without starting the new desktop process.
launch=true
if [ "${1:-}" = --no-launch ]; then launch=false; shift; fi
if [ "$#" -gt 1 ]; then echo "usage: $0 [--no-launch] [Blazar.app]" >&2; exit 1; fi
NEW="${1:-$ROOT/target/bundle.noindex/Blazar.app}"
APP=/Applications/Blazar.app
DATA="$HOME/Library/Application Support/ai.blazar.Blazar"
PROFILE_DIR="$DATA/profiles/${BLAZAR_PROFILE:-default}"
DB="$PROFILE_DIR/blazar.sqlite"
ROLLBACK="$DATA/backups/rollback.noindex"
LOG="$ROOT/target/install.log"
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister

[ -x "$NEW/Contents/MacOS/blazar-desktop" ] || { echo "no app bundle at $NEW"; exit 1; }
if [ "$launch" = true ] && [ -z "${BLAZAR_INSTALL_DETACHED:-}" ]; then
  mkdir -p "$(dirname "$LOG")"
  BLAZAR_INSTALL_DETACHED=1 nohup perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' \
    /bin/bash "$0" "$NEW" > "$LOG" 2>&1 < /dev/null &
  echo "installing in the background; progress in $LOG"
  exit 0
fi

stamp() { date +%Y%m%d-%H%M%S; }
version_of() { plutil -extract CFBundleVersion raw -o - "$1/Contents/Info.plist" 2>/dev/null || echo unknown; }
to_trash() {
  local dest
  dest="$HOME/.Trash/$(basename "$1" .app)-$(stamp)-$$.app"
  "$LSREGISTER" -u "$1" 2>/dev/null || true
  mv "$1" "$dest" || return 1
  echo "moved to the Trash: $dest"
}

mkdir -p "$ROLLBACK"
exec 9>"$ROLLBACK/install.lock"
if ! perl -MFcntl=:flock -e 'exit(flock(STDIN, LOCK_EX | LOCK_NB) ? 0 : 1)' <&9; then
  echo "another Blazar install is in progress" >&2
  exit 1
fi
bundle_id=$(plutil -extract CFBundleIdentifier raw -o - "$NEW/Contents/Info.plist")
[ "$bundle_id" = ai.blazar.desktop ] || { echo "unexpected bundle: $bundle_id" >&2; exit 1; }
codesign --verify --deep --strict "$NEW"

if [ -f "$DB" ]; then
  remote=$(sqlite3 -readonly "$DB" \
    "SELECT COUNT(*) FROM sessions WHERE status = 'running' AND COALESCE(node, 'local') <> 'local';")
  if [ "$remote" != "0" ]; then
    echo "an agent is running on a remote machine ($remote); install when it is idle"
    exit 2
  fi
  # Compressed, mode 600, rotated (newest 5, at most 14 days) — see
  # db-backup.sh. Older uncompressed *.bak-* files are left alone.
  backup=$("$ROOT/scripts/db-backup.sh" --label install "$DB")
  echo "database backed up: $backup"
fi

old=$(pgrep -f "^$APP/Contents/MacOS/blazar-desktop$" | head -1 || true)

kept="$ROLLBACK/Blazar-$(stamp)-$$.app"
python3 "$ROOT/scripts/replace-macos-app.py" "$NEW" "$APP" "$kept"
if [ -d "$kept" ]; then
  "$LSREGISTER" -u "$kept" 2>/dev/null || true
  for previous in "$ROLLBACK"/*.app; do
    if [ "$previous" != "$kept" ]; then
      to_trash "$previous" || echo "could not rotate old backup: $previous" >&2
    fi
  done
fi
"$LSREGISTER" -f "$APP" 2>/dev/null || true
echo "installed build $(version_of "$APP")"
case "$NEW" in
  "$ROOT/target/bundle.noindex/Blazar.app")
    "$LSREGISTER" -u "$NEW" 2>/dev/null || true
    rm -rf "$NEW"
    echo "removed the staged copy"
    ;;
esac

if [ -n "$old" ]; then
  kill -TERM "$old"
  for _ in $(seq 1 40); do
    kill -0 "$old" 2>/dev/null || break
    sleep 0.5
  done
  if kill -0 "$old" 2>/dev/null; then
    echo "the old app ($old) did not quit; quit it and open $APP yourself"
    exit 3
  fi
fi

if [ "$launch" = false ]; then exit 0; fi

new=""
for attempt in 1 2 3 4 5; do
  env -i HOME="$HOME" USER="$USER" LOGNAME="$USER" SHELL="$SHELL" TMPDIR="$TMPDIR" \
    SSH_AUTH_SOCK="$(launchctl getenv SSH_AUTH_SOCK)" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
    open -a "$APP" 9>&- || echo "open failed (attempt $attempt)"
  for _ in $(seq 1 20); do
    new=$(pgrep -f "^$APP/Contents/MacOS/blazar-desktop$" | head -1 || true)
    if [ -n "$new" ] && [ "$new" != "$old" ]; then
      break 2
    fi
    sleep 0.5
  done
  new=""
  sleep 2
done
if [ -z "$new" ]; then
  echo "Blazar did not come back up after 5 tries; open $APP yourself"
  exit 4
fi
echo "running: pid $new, started $(ps -o lstart= -p "$new")"
