#!/usr/bin/env bash
# Back up a Blazar database: a consistent online copy (sqlite3 .backup),
# compressed (zstd, else gzip), mode 600, then rotated.
#
#   scripts/db-backup.sh [--label NAME] [--keep N] [--days D] <blazar.sqlite>
#
# Writes <db>.bak-<YYYYmmdd-HHMMSS>[-NAME].sqlite.zst (or .gz) next to the
# database and prints its path. Rotation keeps the newest N (default 5) and
# drops anything older than D days (default 14) — but only among the
# compressed backups this script writes. Older uncompressed *.bak* files are
# never touched here; deleting those is the user's call.
set -euo pipefail

keep=${BLAZAR_BACKUP_KEEP:-5}
days=${BLAZAR_BACKUP_DAYS:-14}
label=""
while [ "$#" -gt 1 ]; do
  case "$1" in
    --label) label="$2"; shift 2 ;;
    --keep) keep="$2"; shift 2 ;;
    --days) days="$2"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
[ "$#" -eq 1 ] || { echo "usage: $0 [--label NAME] [--keep N] [--days D] <db>" >&2; exit 2; }
db="$1"
[ -f "$db" ] || { echo "no database at $db" >&2; exit 1; }
case "$keep$days" in *[!0-9]*) echo "--keep and --days take whole numbers" >&2; exit 2 ;; esac
[ "$keep" -ge 1 ] || { echo "--keep must be at least 1" >&2; exit 2; }
case "$label" in *[!A-Za-z0-9_-]*) echo "label: letters, digits, - and _ only" >&2; exit 2 ;; esac

dir=$(cd "$(dirname "$db")" && pwd)
base=$(basename "$db")
umask 077
tmp=$(mktemp "$dir/.$base.backup.XXXXXX")
trap 'rm -f "$tmp" "$tmp.zst" "$tmp.gz"' EXIT
sqlite3 -readonly "$db" ".backup '$tmp'"
if command -v zstd >/dev/null 2>&1; then
  zstd -q -T0 -10 --rm "$tmp" -o "$tmp.zst"; ext=zst
else
  gzip -6 "$tmp"; ext=gz
fi
name="$base.bak-$(date +%Y%m%d-%H%M%S)${label:+-$label}.sqlite.$ext"
mv "$tmp.$ext" "$dir/$name"
chmod 600 "$dir/$name"
trap - EXIT
echo "$dir/$name"

# Rotation: only this script's compressed backups of this database.
shopt -s nullglob
mine=("$dir/$base".bak-*.sqlite.zst "$dir/$base".bak-*.sqlite.gz)
[ "${#mine[@]}" -gt 0 ] || exit 0
# Newest first by name (the stamp sorts by time). macOS ships bash 3.2:
# no mapfile.
cutoff=$(( $(date +%s) - days * 86400 ))
i=0
printf '%s\n' "${mine[@]}" | sort -r | while IFS= read -r f; do
  i=$((i + 1))
  [ "$f" = "$dir/$name" ] && continue
  mtime=$(stat -f %m "$f" 2>/dev/null || stat -c %Y "$f")
  if [ "$i" -gt "$keep" ] || [ "$mtime" -lt "$cutoff" ]; then
    rm -f -- "$f"
  fi
done
