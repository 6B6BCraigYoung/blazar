#!/bin/sh
# Package the macOS host helper and the trusted static PID 1 for offline Linux tests.
set -eu
project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
engine="$project/apps/desktop/engine"
mkdir -p "$engine"
case "$(uname -s)" in Darwin) ;; *) echo "The VM helper requires macOS and Xcode." >&2; exit 1 ;; esac
sh "$project/apps/desktop/test-vm/build.sh" "$engine/blazar-test-vm"
cd "$project/tools/test-vm-guest"
CGO_ENABLED=0 GOOS=linux GOARCH=arm64 GOTOOLCHAIN=local GOPROXY=off \
    "${BLAZAR_GO:-go}" build -trimpath -ldflags='-s -w -buildid=' -o "$engine/blazar-test-init" .
