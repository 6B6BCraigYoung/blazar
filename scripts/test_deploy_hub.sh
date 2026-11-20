#!/usr/bin/env bash
# Exercises scripts/deploy-hub.sh against fake hubs on loopback:
# a good one deploys, one that never starts its proxy is rolled back.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'kill $(cat "$work/pid" 2>/dev/null) 2>/dev/null || true; rm -rf "$work"' EXIT

hub_port=$((20000 + RANDOM % 20000))
proxy_port=$((hub_port + 1))

# A "hub" is a shell script: argument 1 = whether it starts the proxy.
make_hub() { # name, with_proxy
  cat > "$work/$1" <<HUB
#!/usr/bin/env bash
echo "version-$1" >> "$work/versions"
python3 - "$hub_port" "$proxy_port" "$2" "$work/hub.log" <<'PY' &
import socket, sys, time
hub, proxy, with_proxy, log = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3] == "1", sys.argv[4]
socks = []
for p in [hub] + ([proxy] if with_proxy else []):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", p)); s.listen(); socks.append(s)
if with_proxy:
    open(log, "a").write("INFO 凭据代理在 127.0.0.1:%d\n" % proxy)
time.sleep(3600)
PY
echo \$! > "$work/pid"
wait
HUB
  chmod +x "$work/$1"
}

make_hub old 1; make_hub good 1; make_hub bad 0
cp "$work/old" "$work/installed"
: > "$work/hub.log"
export BLAZAR_REMOTE_BIN="$work/installed" BLAZAR_HUB_LOG="$work/hub.log" \
  BLAZAR_HUB_PORT=$hub_port BLAZAR_PROXY_PORT=$proxy_port BLAZAR_DEPLOY_WAIT=6 \
  BLAZAR_RESTART_CMD="kill \$(cat '$work/pid' 2>/dev/null) 2>/dev/null; sleep 0.5; (nohup '$work/installed' >/dev/null 2>&1 &); sleep 0.2"

( nohup "$work/installed" >/dev/null 2>&1 & ); sleep 1

echo "== good hub deploys"
"$here/deploy-hub.sh" local "$work/good"
cmp -s "$work/good" "$work/installed" || { echo "FAIL: good hub not installed"; exit 1; }

echo "== hub without a proxy is rolled back"
if "$here/deploy-hub.sh" local "$work/bad"; then echo "FAIL: bad hub was accepted"; exit 1; fi
cmp -s "$work/good" "$work/installed" || { echo "FAIL: not rolled back to the previous hub"; exit 1; }
ls "$work"/installed.bak.* >/dev/null
tail -n1 "$work/versions" | grep -q version-good || { echo "FAIL: previous hub not running"; exit 1; }
echo "PASS"
