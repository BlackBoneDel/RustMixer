#!/usr/bin/env bash
# Prepares the offline Linux verification harness.
#
# 1. Installs a Rust toolchain from PyPI (`rustc-bin`, the only compiler
#    registry reachable from the sandbox) into $TOOLCHAIN (default /tmp/rustenv2).
# 2. Runs fetch-crates.sh to populate $VENDOR (default /tmp/verify-vendor).
#
# Usage: tools/linux-verify/bootstrap.sh [TOOLCHAIN_DIR] [VENDOR_DIR]
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TOOLCHAIN="${1:-/tmp/rustenv2}"
VENDOR="${2:-/tmp/verify-vendor}"

if [ ! -x "$TOOLCHAIN/rust/bin/cargo" ]; then
    echo "installing rustc-bin 1.100.1 into $TOOLCHAIN"
    python3 -m pip install --quiet --no-input --target "$TOOLCHAIN" rustc-bin==1.100.1
fi
[ -x "$TOOLCHAIN/rust/bin/cargo" ] || { echo "cargo missing in $TOOLCHAIN" >&2; exit 1; }

bash "$HERE/fetch-crates.sh" "$VENDOR"

echo "toolchain: $TOOLCHAIN/rust/bin"
echo "vendor:    $VENDOR"
