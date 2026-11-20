#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
    echo 'Usage: build.sh /absolute/path/to/blazar-test-vm' >&2
    exit 64
fi
case "$1" in
    /*) ;;
    *) echo 'Output path must be absolute.' >&2; exit 64 ;;
esac
src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/blazar-build-test-vm.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
/usr/bin/xcrun --sdk macosx swiftc -parse-as-library -O -swift-version 5 \
    -target arm64-apple-macos12.0 -framework Virtualization \
    -module-cache-path "$work/modules" "$src/TestVM.swift" -o "$work/blazar-test-vm"
/usr/bin/codesign --force --sign - --timestamp=none --identifier ai.blazar.test-vm \
    --entitlements "$src/entitlements.plist" "$work/blazar-test-vm"
/usr/bin/codesign --verify --strict "$work/blazar-test-vm"
mkdir -p -- "$(dirname -- "$1")"
/usr/bin/install -m 755 "$work/blazar-test-vm" "$1"
