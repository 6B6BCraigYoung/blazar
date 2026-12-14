#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
SRC="$ROOT/target/bundle.noindex/Blazar.app"
PROFILE="${BLAZAR_DEV_PROFILE-dev}"
# profile.rs falls back to "default" for invalid input. macOS volumes can
# also treat DEFAULT and default as the same directory.
case "$PROFILE" in
  ''|*[!a-zA-Z0-9_-]*|[Dd][Ee][Ff][Aa][Uu][Ll][Tt])
    echo "开发实例须使用独立的非 default 名称，只允许英文字母、数字、连字符和下划线" >&2
    exit 2 ;;
esac
DEV="$ROOT/target/dev-instance.noindex/$PROFILE/Blazar Dev.app"
BIN="$DEV/Contents/MacOS/blazar-desktop"
DEV_HOME="${BLAZAR_DEV_HOME:-$HOME}"
DATA="$DEV_HOME/Library/Application Support/ai.blazar.Blazar/profiles/$PROFILE"
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister

if [[ "$DEV_HOME" != /* || -L "$DATA" || -L "$DATA/blazar.sqlite" || -L "$DATA/hub.session" || -L "$DATA/hub.port" ]]; then
  echo "开发实例需要绝对 HOME 路径，数据目录、数据库和连接文件不能是符号链接" >&2
  exit 2
fi

dev_pids() {
  # Compare executable paths, not regular expressions or command-line prefixes.
  ps -axww -o pid=,comm= | DEV_BIN="$BIN" awk '{
    pid=$1; sub(/^[[:space:]]*[[:digit:]]+[[:space:]]+/, "")
    if ($0 == ENVIRON["DEV_BIN"]) print pid
  }'
}

pid() {
  dev_pids | sed -n '1p'
}

configure_dev_plist() {
  local plist="$1"
  plutil -replace CFBundleIdentifier -string ai.blazar.desktop.dev "$plist"
  plutil -replace CFBundleName -string "Blazar Dev" "$plist"
  plutil -replace CFBundleDisplayName -string "Blazar Dev" "$plist"
  plutil -remove CFBundleDocumentTypes "$plist" 2>/dev/null || true
  # Finder uses LaunchServices and does not receive the script's open --env.
  plutil -replace LSEnvironment -json '{"BLAZAR_DEV_INSTANCE":"1","BLAZAR_MESH_DISCOVERY":"0","BLAZAR_REMOTE_HUB_URL":""}' "$plist"
  plutil -insert LSEnvironment.BLAZAR_PROFILE -string "$PROFILE" "$plist"
  plutil -insert LSEnvironment.HOME -string "$DEV_HOME" "$plist"
}

check_dev_bundle() {
  local plist="$DEV/Contents/Info.plist"
  [[ "$(plutil -extract CFBundleIdentifier raw -o - "$plist")" == ai.blazar.desktop.dev &&
     "$(plutil -extract LSEnvironment.BLAZAR_DEV_INSTANCE raw -o - "$plist")" == 1 &&
     "$(plutil -extract LSEnvironment.BLAZAR_PROFILE raw -o - "$plist")" == "$PROFILE" &&
     "$(plutil -extract LSEnvironment.HOME raw -o - "$plist")" == "$DEV_HOME" ]] || {
    echo "开发包缺少隔离设置或与当前环境不匹配，请用对应配置重新 build" >&2
    return 1
  }
}

build() {
  [ -z "$(pid)" ] || { echo "请先停止此开发实例再构建" >&2; return 1; }
  BLAZAR_BUNDLES=app "$ROOT/scripts/package-macos.sh"
  "$LSREGISTER" -u "$SRC" 2>/dev/null || true
  rm -rf "$DEV"
  mkdir -p "$(dirname "$DEV")"
  ditto "$SRC" "$DEV"
  configure_dev_plist "$DEV/Contents/Info.plist"
  "$ROOT/scripts/local-signing.sh" sign "$DEV"
}

stop() {
  local ps p
  ps=$(dev_pids)
  [ -z "$ps" ] && return 0
  check_dev_bundle
  kill -TERM $ps 2>/dev/null || true
  for _ in $(seq 1 40); do
    [ -z "$(dev_pids)" ] && return 0
    sleep 0.25
  done
  for p in $ps; do
    if dev_pids | grep -qx "$p"; then kill -KILL "$p" 2>/dev/null || true; fi
  done
}

url() {
  local port
  port=$(cat "$DATA/hub.port" 2>/dev/null || true)
  [[ "$port" =~ ^[1-9][0-9]{0,4}$ && "$port" -le 65535 ]] && echo "http://127.0.0.1:$port"
}

owns_listener() {
  [ -n "$1" ] && [ -n "$2" ] &&
    lsof -nP -a -p "$1" -iTCP@127.0.0.1:"${2##*:}" -sTCP:LISTEN -t >/dev/null
}

start() {
  [ -x "$BIN" ] || build
  check_dev_bundle
  stop
  env -u ANTHROPIC_BASE_URL -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY -u BLAZAR_LOGIN_PATH -u BLAZAR_REMOTE_HUB_URL \
    open -n -g -a "$DEV" --env "BLAZAR_PROFILE=$PROFILE" --env BLAZAR_DEV_INSTANCE=1 \
    --env "BLAZAR_UI_DRIVER=${BLAZAR_UI_DRIVER:-1}" \
    --env "BLAZAR_MESH_DISCOVERY=${BLAZAR_MESH_DISCOVERY:-0}" \
    ${BLAZAR_DEV_HOME:+--env "HOME=$BLAZAR_DEV_HOME"} \
    ${RUST_LOG:+--env "RUST_LOG=$RUST_LOG"} \
    ${BLAZAR_WINDOW_SIZE:+--env "BLAZAR_WINDOW_SIZE=$BLAZAR_WINDOW_SIZE"} \
    ${BLAZAR_DEV_DOWNLOAD_DIR:+--env "BLAZAR_DEV_DOWNLOAD_DIR=$BLAZAR_DEV_DOWNLOAD_DIR"} \
    ${BLAZAR_DEV_PICK_FOLDER:+--env "BLAZAR_DEV_PICK_FOLDER=$BLAZAR_DEV_PICK_FOLDER"} \
    ${BLAZAR_DEV_PATH:+--env "PATH=$BLAZAR_DEV_PATH"} \
    ${BLAZAR_DEV_UPDATER_URL:+--env "BLAZAR_DEV_UPDATER_URL=$BLAZAR_DEV_UPDATER_URL"} \
    ${BLAZAR_DEV_UPDATER_PUBKEY:+--env "BLAZAR_DEV_UPDATER_PUBKEY=$BLAZAR_DEV_UPDATER_PUBKEY"} \
    --args -ApplePersistenceIgnoreState YES
  for _ in $(seq 1 120); do
    local p u
    p=$(pid)
    u=$(url || true)
    if owns_listener "$p" "$u" && curl -fsS -o /dev/null "$u/" 2>/dev/null; then
      [ "${BLAZAR_UI_DRIVER:-1}" = 1 ] && wait_page
      [ "${BLAZAR_DEV_LINK_ACCOUNT:-0}" = 1 ] && link_account
      echo "已启动：pid ${p}，$u"
      return 0
    fi
    sleep 0.5
  done
  echo "开发实例没有在 60 秒内就绪，日志：$DATA/logs/desktop.log" >&2
  return 1
}

status() {
  local p
  p=$(pid)
  if [ -n "$p" ]; then
    echo "运行中：pid ${p}，$(url || echo 无地址)，数据目录 $DATA"
  else
    echo "没有运行"
    return 1
  fi
}

shot() {
  local name="${1:-}" p id reply path
  p=$(pid)
  [ -z "$p" ] && { echo "开发实例没有运行" >&2; return 1; }
  reply=$(ui "$(jq -cn --arg name "$name" '{action: "shot"} + (if $name == "" then {} else {name: $name} end)')" 2>/dev/null || true)
  path=$(jq -r '.path // empty' <<<"$reply" 2>/dev/null || true)
  if [ -n "$path" ]; then
    echo "$path"
    return 0
  fi
  echo "界面驱动没有截到图，改用 screencapture：$(jq -r '.error // empty' <<<"$reply" 2>/dev/null || echo "$reply")" >&2
  local out="$ROOT/target/dev-instance.noindex/$PROFILE/${name:-shot.png}"
  id=$(swift - "$p" <<'EOF'
import CoreGraphics
let pid = Int(CommandLine.arguments[1]) ?? 0
let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
for w in list where (w["kCGWindowOwnerPID"] as? Int) == pid && (w["kCGWindowLayer"] as? Int) == 0 {
  print(w["kCGWindowNumber"]!)
  break
}
EOF
)
  [ -z "$id" ] && { echo "开发实例的窗口不在屏幕上" >&2; return 1; }
  screencapture -x -o -l"$id" "$out"
  echo "$out"
}

wait_page() {
  for _ in $(seq 1 40); do
    case "$(ui '{"action":"init","timeout_ms":1000}' 2>/dev/null)" in
      *'"ok":true'*) return 0 ;;
    esac
    sleep 0.25
  done
  echo "页面还没有连上界面驱动" >&2
}

ui() {
  [ -n "$(pid)" ] || { echo "开发实例没有运行" >&2; return 1; }
  hub_api "$DATA/hub.session" POST /api/dev/ui "$1"
  echo
}

hub_api() {
  local session="$1" base token p
  [ -f "$session" ] || return 1
  base=$(plutil -extract url raw -o - "$session")
  # A copied or stale hub.session must never direct a write to another Hub.
  if [ "$session" = "$DATA/hub.session" ]; then
    p=$(pid)
    if [ "$base" != "$(url)" ] || ! owns_listener "$p" "$base"; then
      echo "连接文件与本开发实例的监听端口不匹配" >&2
      return 1
    fi
  fi
  token=$(plutil -extract token raw -o - "$session")
  curl -sS -m 10 -X "$2" "$base$3" -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' ${4:+--data "$4"}
}

host_session() {
  local root="$HOME/Library/Application Support/ai.blazar.Blazar" f
  for f in "$root/hub/hub.session" "$root/profiles/default/hub.session"; do
    [ "$f" = "$DATA/hub.session" ] && continue
    [ -f "$f" ] || continue
    hub_api "$f" GET /api/about >/dev/null 2>&1 && { echo "$f"; return 0; }
  done
  return 1
}

link_account() {
  local host src dir label mine id
  host=$(host_session) || { echo "所在机器上没有在运行的正式 hub，Claude 账号保持原样" >&2; return 0; }
  src=$(hub_api "$host" GET /api/accounts | jq -r '
    .accounts
    | map(select(.provider == "claude" and .kind == "token" and (.disabled | not) and .config_dir != null and .linked == null))
    | (map(select(.status == "ok")) + .)[0]
    | if . then [.config_dir, .label] | @tsv else empty end' || true)
  [ -n "$src" ] || { echo "所在 hub 没有可用的 token 账号，Claude 账号保持原样" >&2; return 0; }
  IFS=$'\t' read -r dir label <<<"$src"
  mine=$(hub_api "$DATA/hub.session" GET /api/accounts || true)
  id=$(jq -r --arg f "$dir/.blazar-oauth-token" '.accounts[]? | select(.linked == $f) | .id' <<<"$mine" | head -1)
  if [ -z "$id" ]; then
    id=$(hub_api "$DATA/hub.session" POST /api/accounts \
      "$(jq -cn --arg l "${label}（引用）" --arg f "$dir/.blazar-oauth-token" '{provider: "claude", label: $l, token_file: $f}')" \
      | jq -r '.id // empty' || true)
  fi
  [ -n "$id" ] || { echo "建不了引用账号，Claude 账号保持原样" >&2; return 0; }
  hub_api "$DATA/hub.session" PUT /api/accounts/mode "$(jq -cn --arg id "$id" '{provider: "claude", mode: $id}')" >/dev/null
  echo "Claude 账号：引用所在 hub 的「${label}」"
}

case "${1:-status}" in
  build) build ;;
  start) start ;;
  stop) stop ;;
  restart) stop; start ;;
  status) status ;;
  url) url ;;
  shot) shot "${2:-}" ;;
  ui) ui "${2:?用法：dev-instance.sh ui '<JSON 命令>'}" ;;
  link) link_account ;;
  *)
    echo "用法：dev-instance.sh build|start|stop|restart|status|url|shot [文件名]|ui '<JSON>'|link" >&2
    echo "环境变量：BLAZAR_DEV_LINK_ACCOUNT=1 让 start 自动引用所在 hub 的 token 账号（默认 0 不引用；link 随时可手动引用）" >&2
    exit 2 ;;
esac
