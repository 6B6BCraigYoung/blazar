#!/usr/bin/env bash
# Replace the blazar-hub binary on a machine, and roll back by itself if the new
# one does not come up healthy.
set -euo pipefail

usage() {
  cat <<'USAGE'
usage: scripts/deploy-hub.sh <ssh-host|local> <new-blazar-hub-binary>

Copies the binary to the host, keeps the old one as <bin>.bak.<timestamp>,
swaps it in and restarts the service. Within BLAZAR_DEPLOY_WAIT seconds
(default 30) the new hub must:
  - listen on the hub port (BLAZAR_HUB_PORT, default 7777)
  - listen on the credential proxy port (BLAZAR_PROXY_PORT, default 7890;
    set it to 0 to skip when the proxy port is random)
  - log "凭据代理在 127.0.0.1:" after the restart
Otherwise the backup is put back, the service restarted, and the script exits 1.

environment:
  BLAZAR_REMOTE_BIN     path of the installed binary on the host
                        (default: ExecStart of the blazar-hub systemd user unit)
  BLAZAR_HUB_LOG        hub log on the host
                        (default: ~/.local/share/blazar/hub/logs/hub.log)
  BLAZAR_RESTART_CMD    command that restarts the hub on the host
                        (default: systemctl --user restart blazar-hub.service)
  BLAZAR_HUB_PORT, BLAZAR_PROXY_PORT, BLAZAR_DEPLOY_WAIT   see above

"local" runs everything on this machine instead of over ssh.
USAGE
}

[ $# -eq 2 ] || { usage; exit 2; }
host=$1
new=$2
[ -f "$new" ] || { echo "no such file: $new" >&2; exit 2; }

# Runs on the target machine. Reads its settings from the environment.
remote_part() {
  set -euo pipefail
  hub_port=${BLAZAR_HUB_PORT:-7777}
  proxy_port=${BLAZAR_PROXY_PORT:-7890}
  wait_s=${BLAZAR_DEPLOY_WAIT:-30}
  log=${BLAZAR_HUB_LOG:-$HOME/.local/share/blazar/hub/logs/hub.log}
  restart=${BLAZAR_RESTART_CMD:-systemctl --user restart blazar-hub.service}
  bin=${BLAZAR_REMOTE_BIN:-}
  staged=$1

  if [ -z "$bin" ]; then
    bin=$(systemctl --user show blazar-hub.service -p ExecStart 2>/dev/null \
      | sed -n 's/.*path=\([^ ;]*\).*/\1/p' | head -n1)
  fi
  [ -n "$bin" ] || { echo "cannot tell where blazar-hub is installed; set BLAZAR_REMOTE_BIN" >&2; return 2; }

  listening() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
  lines() { [ -f "$log" ] && wc -l < "$log" | tr -d ' ' || echo 0; }

  # 0 = healthy. Prints what is wrong otherwise. $1 = log line count before restart.
  healthy() {
    local from=$1 deadline=$((SECONDS + wait_s)) hub=0 prox=0 logged=0
    while :; do
      listening "$hub_port" && hub=1 || hub=0
      if [ "$proxy_port" = 0 ]; then prox=1; else listening "$proxy_port" && prox=1 || prox=0; fi
      if [ -f "$log" ] && tail -n +"$((from + 1))" "$log" | grep -q '凭据代理在 127.0.0.1:'; then logged=1; fi
      [ "$hub$prox$logged" = 111 ] && return 0
      [ "$SECONDS" -ge "$deadline" ] && break
      sleep 1
    done
    echo "unhealthy after ${wait_s}s: hub port $hub_port listening=$hub, proxy port $proxy_port listening=$prox, proxy startup logged=$logged" >&2
    return 1
  }

  backup="$bin.bak.$(date +%Y%m%d%H%M%S)"
  cp -p "$bin" "$backup"
  echo "backup: $backup"
  chmod +x "$staged"
  mv -f "$staged" "$bin"

  mark=$(lines)
  echo "restarting with the new binary"
  sh -c "$restart"
  if healthy "$mark"; then
    echo "deployed: hub and credential proxy are up"
    return 0
  fi

  echo "rolling back to $backup" >&2
  cp -p "$backup" "$bin"
  mark=$(lines)
  sh -c "$restart"
  if healthy "$mark"; then
    echo "rolled back; the old hub is serving again" >&2
  else
    echo "ROLLBACK ALSO UNHEALTHY: check $log by hand" >&2
  fi
  return 1
}

env_pass() {
  for v in BLAZAR_REMOTE_BIN BLAZAR_HUB_LOG BLAZAR_RESTART_CMD BLAZAR_HUB_PORT BLAZAR_PROXY_PORT BLAZAR_DEPLOY_WAIT; do
    [ -n "${!v+x}" ] && printf '%s=%q ' "$v" "${!v}"
  done
  return 0
}

if [ "$host" = local ]; then
  staged="$(mktemp "${TMPDIR:-/tmp}/blazar-hub.new.XXXXXX")"
  cp "$new" "$staged"
  remote_part "$staged"
else
  staged=".blazar-hub.new.$$"
  scp -q "$new" "$host:$staged"
  # shellcheck disable=SC2029
  ssh "$host" "$(env_pass) bash -s -- '$staged'" <<REMOTE
$(declare -f remote_part)
remote_part "\$1"
REMOTE
fi
