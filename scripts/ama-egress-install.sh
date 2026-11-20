#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
usage: scripts/ama-egress-install.sh [--via ALIAS] AMA_ALIAS...

Provisions the confined credential-egress channel between the Blazar hub
machine (default alias `ali`) and each account's bound AMA.

Run this on an admin machine (the laptop) that can already SSH to both the hub
alias and every AMA alias. For each AMA it:

  1. installs crates/hub/src/agent/ama_egress/agent.py at ~/.blazar/agent.py
  2. creates the private credential root ~/.blazar/egress (mode 700)
  3. generates a dedicated ed25519 key on the hub at ~/.blazar/ama-egress
  4. authorizes that key on the AMA with a forced command:
       restrict,command="python3 -I -S <home>/.blazar/agent.py"
     The key can only invoke the agent - it cannot open a shell or read files.
  5. writes a managed Host <alias> block on the hub pointing at the AMA's
     resolved address, using only the egress key, and seeds the host key.

Start the hub service on the hub machine afterwards with the AMA route that
matches how you provisioned it:

  BLAZAR_AMA_VIA=direct scripts/hub-service.sh install   # hub reaches AMAs itself
  scripts/hub-service.sh install                          # keep jumping via `ali`

environment:
  VIA        hub alias the egress key and config are written on (default: ali)
EOF
}

via=${VIA:-ali}
amas=()
while [ $# -gt 0 ]; do
  case "$1" in
    --via) via=$2; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) amas+=("$1"); shift ;;
  esac
done
[ "${#amas[@]}" -gt 0 ] || { usage; exit 2; }

agent="$(cd "$(dirname "$0")" && pwd)/../crates/hub/src/agent/ama_egress/agent.py"
[ -f "$agent" ] || { echo "agent.py not found at $agent" >&2; exit 1; }

resolve() { # $1 alias -> "user host port" per this machine's ssh config
  ssh -G "$1" 2>/dev/null | awk '
    $1=="hostname" {h=$2}
    $1=="user" {u=$2}
    $1=="port" {p=$2}
    END {print u, h, p}'
}

# Dedicated egress key on the hub machine. The private half never leaves it.
echo "== ensuring egress key on $via =="
ssh "$via" '
  set -e
  mkdir -p "$HOME/.blazar" && chmod 700 "$HOME/.blazar"
  if [ ! -f "$HOME/.blazar/ama-egress" ]; then
    ssh-keygen -q -t ed25519 -N "" -C "blazar-egress@$(hostname -s)" \
      -f "$HOME/.blazar/ama-egress"
  fi
  chmod 600 "$HOME/.blazar/ama-egress"
' || { echo "cannot reach $via" >&2; exit 1; }
pubkey=$(ssh "$via" 'cat "$HOME/.blazar/ama-egress.pub"')
[ -n "$pubkey" ] || { echo "no public key read from $via" >&2; exit 1; }

for ama in "${amas[@]}"; do
  read -r user host port <<<"$(resolve "$ama")"
  [ -n "${host:-}" ] || { echo "cannot resolve $ama through ssh config" >&2; exit 1; }
  [ -n "${user:-}" ] || user="$USER"
  port=${port:-22}
  echo "== $ama -> $user@$host:$port =="

  home=$(ssh "$ama" 'printf %s "$HOME"')
  [ -n "$home" ] || { echo "cannot resolve home on $ama" >&2; exit 1; }
  py=$(ssh "$ama" 'command -v python3 || true')
  [ -n "$py" ] || { echo "python3 not found on $ama" >&2; exit 1; }

  # Install the agent and its private credential root.
  ssh "$ama" '
    set -e
    mkdir -p "$HOME/.blazar" "$HOME/.blazar/egress"
    chmod 700 "$HOME/.blazar" "$HOME/.blazar/egress"
  '
  scp -q "$agent" "$ama:$home/.blazar/agent.py"
  ssh "$ama" 'chmod 700 "$HOME/.blazar/agent.py"'

  # Authorize the hub key for the forced command only. The managed line is
  # replaced wholesale so a rotated hub key self-heals on re-run.
  line="restrict,command=\"$py -I -S '$home/.blazar/agent.py'\" $pubkey"
  printf '%s\n' "$line" | ssh "$ama" '
    set -e
    mkdir -p "$HOME/.ssh" && chmod 700 "$HOME/.ssh"
    touch "$HOME/.ssh/authorized_keys" && chmod 600 "$HOME/.ssh/authorized_keys"
    line=$(cat)
    sed -i.bak "/blazar-egress@/d" "$HOME/.ssh/authorized_keys" 2>/dev/null || true
    rm -f "$HOME/.ssh/authorized_keys.bak"
    printf "%s\n" "$line" >> "$HOME/.ssh/authorized_keys"
    echo "authorized_keys updated"
  '

  # Managed Host block + seeded host key on the hub, so its SSH client
  # resolves <ama> without borrowing the laptop's config.
  block="# blazar-egress-begin $ama
Host $ama
  HostName $host
  User $user
  Port $port
  IdentityFile ~/.blazar/ama-egress
  IdentitiesOnly yes
# blazar-egress-end"
  printf '%s\n' "$block" | ssh "$via" "
    set -e
    mkdir -p \"\$HOME/.ssh\" && chmod 700 \"\$HOME/.ssh\"
    touch \"\$HOME/.ssh/config\" \"\$HOME/.ssh/known_hosts\"
    chmod 600 \"\$HOME/.ssh/config\" \"\$HOME/.ssh/known_hosts\"
    sed -i.bak -e '/# blazar-egress-begin $ama/,/# blazar-egress-end/d' \
      \"\$HOME/.ssh/config\" 2>/dev/null || true
    rm -f \"\$HOME/.ssh/config.bak\"
    cat >> \"\$HOME/.ssh/config\"
    ssh-keygen -R '$host' -f \"\$HOME/.ssh/known_hosts\" >/dev/null 2>&1 || true
    ssh-keygen -R '[$host]:$port' -f \"\$HOME/.ssh/known_hosts\" >/dev/null 2>&1 || true
    ssh-keyscan -H -p $port -T 8 '$host' >> \"\$HOME/.ssh/known_hosts\" 2>/dev/null
  "
done

cat <<EOF

Done. Remaining on $via:

  - install blazar-hub (cargo build -p blazar-hub --release, copy the binary)
  - start it with the AMA route you provisioned:
      BLAZAR_AMA_VIA=direct scripts/hub-service.sh install
    (omit the env override only if AMAs are still reached through a jump host)

  - enroll each Claude subscription account so its egress_node matches the
    alias used above, then run one end-to-end prompt and check the workspace
    only ever sees a blz- credential.

EOF
