#!/usr/bin/env bash
# 把各台机器上 Blazar 用的 Claude Code 统一到同一个官方版本。
#
# 只有 --via 指定的机器（默认 ama-0）会访问 downloads.claude.ai：在那台机器上下载
# manifest 和各平台的二进制，按 manifest 里的 sha256 校验，再由这台电脑用 scp
# 转拷到各台机器，装进 ~/.blazar/agents/claude/<版本>/claude，并把
# ~/.blazar/bin/claude 指过去。布局和 Blazar 自带的安装器（remote_cli.rs）一样；
# Blazar 起 CLI 时 ~/.blazar/bin 排在 PATH 最前面，所以会用上这个版本。
# 各台机器上原有的 claude、设置和登录都不动。
#
# 用法：
#   bash scripts/unify-claude.sh [--via 机器] <版本号|latest> <机器>...
# 机器写 ~/.ssh/config 里的名字，local 表示这台电脑。例如：
#   bash scripts/unify-claude.sh latest local 5090x2 ama-0 ama-1
set -euo pipefail

DIST=https://downloads.claude.ai/claude-code-releases
VIA=ama-0
SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=15)

die() {
  echo "错误：$*" >&2
  exit 1
}

if [ "${1:-}" = "--via" ]; then
  [ $# -ge 2 ] || die "--via 后面要写机器名"
  VIA=$2
  shift 2
fi
[ $# -ge 2 ] || die "用法：bash $0 [--via 机器] <版本号|latest> <机器>..."
command -v python3 >/dev/null || die "这台电脑需要 python3（用来读 manifest）"
WANT=$1
shift
HOSTS=("$@")

# 在某台机器上执行从标准输入读入的脚本，local 表示这台电脑。
# 参数会拼进远端命令行，调用方只传校验过的简单字符串。
on() {
  local host=$1
  shift
  if [ "$host" = local ]; then
    bash -s -- "$@"
  else
    ssh "${SSH_OPTS[@]}" -- "$host" bash -s -- "$@"
  fi
}

if [ "$WANT" = latest ]; then
  WANT=$(on "$VIA" <<<"curl -fsSL --retry 2 --connect-timeout 15 $DIST/latest" | tr -d '[:space:]') ||
    die "在 $VIA 上查不到最新版本"
fi
[[ $WANT =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "版本号格式不对：$WANT"
IFS=. read -r MA MI PA <<<"$WANT"
if ((10#$MA < 2 || (10#$MA == 2 && (10#$MI < 1 || (10#$MI == 1 && 10#$PA < 268))))); then
  echo "注意：$WANT 低于 2.1.268，codex 的 AMA 原生模式核对身份要用到 2.1.268 起才有的字段。" >&2
fi

MANIFEST=$(on "$VIA" <<<"curl -fsSL --retry 2 --connect-timeout 15 $DIST/$WANT/manifest.json") ||
  die "在 $VIA 上取不到 $WANT 的 manifest"

checksum() {
  python3 -c 'import json, sys
print(json.load(sys.stdin)["platforms"][sys.argv[1]]["checksum"])' "$1" <<<"$MANIFEST" 2>/dev/null
}

# 和 remote_cli.rs 里 PLATFORM_SH 的判断一样，输出 manifest 里的平台名。
PLATFORM_SH='os=$(uname -s); arch=$(uname -m)
case "$os" in Linux) os=linux ;; Darwin) os=darwin ;; *) echo "unsupported:$os"; exit 0 ;; esac
case "$arch" in x86_64 | amd64) arch=x64 ;; aarch64 | arm64) arch=arm64 ;; *) echo "unsupported:$arch"; exit 0 ;; esac
suffix=
if [ "$os" = linux ] && { [ -f /lib/libc.musl-x86_64.so.1 ] || [ -f /lib/libc.musl-aarch64.so.1 ] || ldd /bin/ls 2>&1 | grep -q musl; }; then
  suffix=-musl
fi
echo "$os-$arch$suffix"'

# 在 --via 那台机器上下载并校验（已有且校验对就复用），输出缓存文件的路径。
FETCH_SH='set -e
v=$1; plat=$2; sum=$3; dist=$4
d="$HOME/.cache/blazar-unify/$v/$plat"; f="$d/claude"
digest() { (sha256sum "$1" 2>/dev/null || shasum -a 256 "$1") | cut -d" " -f1; }
mkdir -p "$d"
if [ ! -f "$f" ] || [ "$(digest "$f")" != "$sum" ]; then
  curl -fsSL --retry 2 --connect-timeout 15 -o "$f.part" "$dist/$v/$plat/claude"
  mv -f "$f.part" "$f"
fi
[ "$(digest "$f")" = "$sum" ] || { rm -f "$f"; echo "checksum mismatch" >&2; exit 1; }
echo "$f"'

PREPARE_SH='mkdir -p "$HOME/.blazar/agents/claude/$1"'

COPY_ON_VIA_SH='cp -f "$1" "$HOME/.blazar/agents/claude/$2/claude.part"'

# 在目标机器上再校验一次，然后换上并指好 ~/.blazar/bin/claude。
INSTALL_SH='set -e
umask 022
v=$1; sum=$2
R="$HOME/.blazar/agents/claude/$v"; F="$R/claude.part"
S=$( (sha256sum "$F" 2>/dev/null || shasum -a 256 "$F") | cut -d" " -f1)
[ "$S" = "$sum" ] || { rm -f "$F"; echo "checksum mismatch" >&2; exit 1; }
chmod 755 "$F"
mv -f "$F" "$R/claude"
mkdir -p "$HOME/.blazar/bin"
ln -sfn "$R/claude" "$HOME/.blazar/bin/claude"
"$HOME/.blazar/bin/claude" --version'

install_on() {
  local h=$1 plat sum src
  plat=$(on "$h" <<<"$PLATFORM_SH") || {
    echo "连不上"
    return 1
  }
  case "$plat" in unsupported:*)
    echo "不支持的系统或 CPU：${plat#unsupported:}"
    return 1
    ;;
  esac
  sum=$(checksum "$plat") || {
    echo "$WANT 没有 $plat 的版本"
    return 1
  }
  sum=$(printf '%s' "$sum" | tr 'A-F' 'a-f')
  [[ $sum =~ ^[0-9a-f]{64}$ ]] || {
    echo "manifest 里 $plat 的校验值格式不对"
    return 1
  }
  src=$(on "$VIA" "$WANT" "$plat" "$sum" "$DIST" <<<"$FETCH_SH") || {
    echo "在 $VIA 上下载失败"
    return 1
  }
  on "$h" "$WANT" <<<"$PREPARE_SH" || {
    echo "建目录失败"
    return 1
  }
  if [ "$h" = "$VIA" ]; then
    on "$h" "$src" "$WANT" <<<"$COPY_ON_VIA_SH"
  elif [ "$VIA" = local ]; then
    scp -q "${SSH_OPTS[@]}" -- "$src" "$h:.blazar/agents/claude/$WANT/claude.part"
  elif [ "$h" = local ]; then
    scp -q "${SSH_OPTS[@]}" -- "$VIA:$src" "$HOME/.blazar/agents/claude/$WANT/claude.part"
  else
    scp -q -3 "${SSH_OPTS[@]}" -- "$VIA:$src" "$h:.blazar/agents/claude/$WANT/claude.part"
  fi || {
    echo "拷贝失败"
    return 1
  }
  on "$h" "$WANT" "$sum" <<<"$INSTALL_SH" || {
    echo "安装或校验失败"
    return 1
  }
}

echo "目标版本：$WANT（只在 $VIA 上下载）"
failed=0
for h in "${HOSTS[@]}"; do
  if out=$(install_on "$h" 2>&1); then
    echo "$h：$(printf '%s\n' "$out" | tail -n 1)"
  else
    echo "$h：失败，$(printf '%s\n' "$out" | tail -n 1)"
    failed=1
  fi
done
exit "$failed"
