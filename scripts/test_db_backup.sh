#!/usr/bin/env bash
# Tests for scripts/db-backup.sh on a throwaway database.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
db="$work/blazar.sqlite"
sqlite3 "$db" "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2);"
# A legacy uncompressed backup must survive any rotation.
legacy="$work/blazar.sqlite.bak-20261107-195848"
cp "$db" "$legacy"
touch -t 202611070000 "$legacy"

fail() { echo "FAIL: $*"; exit 1; }

out=$("$here/db-backup.sh" --label first "$db")
[ -f "$out" ] || fail "no backup written"
case "$out" in *.sqlite.zst|*.sqlite.gz) ;; *) fail "not compressed: $out" ;; esac
[ "$(stat -f %Lp "$out" 2>/dev/null || stat -c %a "$out")" = 600 ] || fail "mode is not 600"
restored="$work/restored.sqlite"
case "$out" in
  *.zst) zstd -q -d "$out" -o "$restored" ;;
  *.gz) gzip -dc "$out" > "$restored" ;;
esac
[ "$(sqlite3 "$restored" 'SELECT COUNT(*) FROM t')" = 2 ] || fail "backup does not restore"

# Count rotation: with --keep 2 only the two newest of ours remain.
for n in 1 2 3; do sleep 1; "$here/db-backup.sh" --keep 2 --label "n$n" "$db" >/dev/null; done
ours=$(ls "$work"/blazar.sqlite.bak-*.sqlite.* | wc -l | tr -d ' ')
[ "$ours" = 2 ] || fail "expected 2 rotated backups, found $ours"
ls "$work"/blazar.sqlite.bak-*-n3.sqlite.* >/dev/null || fail "newest backup was rotated away"

# Age rotation: an old one of ours goes, the legacy file stays.
old=$(ls "$work"/blazar.sqlite.bak-*-n2.sqlite.*)
touch -t 202601010000 "$old"
sleep 1; "$here/db-backup.sh" --keep 5 --days 14 "$db" >/dev/null
[ ! -e "$old" ] || fail "an expired backup was kept"
[ -f "$legacy" ] || fail "a legacy uncompressed backup was deleted"

# Bad arguments are refused.
if "$here/db-backup.sh" --label 'a b' "$db" 2>/dev/null; then fail "bad label accepted"; fi
if "$here/db-backup.sh" --keep 0 "$db" 2>/dev/null; then fail "keep 0 accepted"; fi
echo "ok"
