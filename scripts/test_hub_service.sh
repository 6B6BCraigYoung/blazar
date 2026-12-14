#!/usr/bin/env bash
# The hub service never inherits the installing shell's proxy settings.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fns=$(sed -n '/^service_vars()/,/^}/p; /^unit_env()/,/^}/p; /^plist_env()/,/^}/p' "$here/hub-service.sh")
out=$(env HTTP_PROXY=http://10.126.126.198:7897 HTTPS_PROXY=http://10.126.126.198:7897 \
  ALL_PROXY=socks5://10.126.126.198:7897 NO_PROXY=127.0.0.1 \
  BLAZAR_AMA_VIA=direct BLAZAR_AMA_NODES='ama-0,!ama-1,ama-2' BLAZAR_PROXY_PORT=7890 bash -c "$fns"$'\n''unit_env; plist_env')
grep -q 'Environment=BLAZAR_AMA_VIA=direct' <<<"$out" || { echo "FAIL: BLAZAR_AMA_VIA not kept"; exit 1; }
grep -q 'Environment=BLAZAR_AMA_NODES=ama-0,!ama-1,ama-2' <<<"$out" || { echo "FAIL: BLAZAR_AMA_NODES not kept"; exit 1; }
grep -q 'Environment=BLAZAR_PROXY_PORT=7890' <<<"$out" || { echo "FAIL: BLAZAR_PROXY_PORT not kept"; exit 1; }
if grep -qi 'proxy=\|<key>[A-Z_]*_PROXY</key>' <<<"$(grep -v BLAZAR_PROXY_PORT <<<"$out")"; then
  echo "FAIL: a proxy variable reached the service definition:"; echo "$out"; exit 1
fi
echo "PASS: hub-service keeps BLAZAR_* settings and drops shell proxies"
