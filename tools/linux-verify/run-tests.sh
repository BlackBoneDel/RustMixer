#!/usr/bin/env bash
# Runs every test in the offline Linux verification harness and prints one
# summary line per crate.
#
# Usage: tools/linux-verify/run-tests.sh [TOOLCHAIN_DIR] [VENDOR_DIR]
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TOOLCHAIN="${1:-/tmp/rustenv2}"
VENDOR="${2:-/tmp/verify-vendor}"

export PATH="$TOOLCHAIN/rust/bin:$PATH"
export LD_LIBRARY_PATH="$TOOLCHAIN/rust/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
# The PyPI toolchain has no self-contained CRT and no lld; use the system
# bfd linker.
export RUSTFLAGS="${RUSTFLAGS:--C link-self-contained=no -C link-arg=-fuse-ld=bfd}"

if [ ! -d "$VENDOR" ]; then
    VENDOR_DIR="$VENDOR" bash "$HERE/bootstrap.sh" "$TOOLCHAIN" "$VENDOR" >/dev/null
fi

# The workspace manifest points at /tmp/verify-vendor; keep the vendor dir in
# sync if a different location was requested.
if [ "$VENDOR" != "/tmp/verify-vendor" ] && [ -d "$VENDOR" ] && [ ! -e /tmp/verify-vendor ]; then
    ln -s "$VENDOR" /tmp/verify-vendor
fi

status=0
run() {
    local label="$1"; shift
    local out
    out="$(cargo test --offline -q -p "$@" 2>&1)"
    local line
    line="$(printf '%s\n' "$out" | grep -E "ok\. [0-9]+ passed|test result: FAILED|^error" | head -1)"
    if [ -z "$line" ]; then line="(no test output)"; fi
    printf "%-12s %s\n" "$label" "$line"
    if ! printf '%s\n' "$out" | grep -q "^test result: ok"; then
        printf '%s\n' "$out" | tail -20
        status=1
    fi
}

cd "$HERE"
run rm-dsp     rm-dsp --lib
run rm-audio   rm-audio --lib
run rm-audio-plugins rm-audio --lib --features clap-plugins
run rm-audio-diag rm-audio --lib --features diagnostics
run rm-config  rm-config --lib
run rm-ipc     rm-ipc --lib
run rm-chat    rm-chat --lib
run rm-chat-chat rm-chat --features chat --lib
run rm-watchdog rm-watchdog --bin rm-watchdog
run rm-ui      rm-ui --bin rustmixer
run rm-ui-ipc  rm-ui --bin rustmixer --features ipc-api
run rm-ui-sb   rm-ui --bin rustmixer --features soundboard
run rm-ui-sbipc rm-ui --bin rustmixer --features soundboard,ipc-api
run rm-ui-ex   rm-ui --bin rustmixer --features exclusive-mode
run rm-ui-exipc rm-ui --bin rustmixer --features exclusive-mode,ipc-api
run rm-ui-chat rm-ui --bin rustmixer --features chat
run rm-ui-chatipc rm-ui --bin rustmixer --features chat,ipc-api
run rm-ui-plugins rm-ui --bin rustmixer --features clap-plugins
run rm-ui-pluginsipc rm-ui --bin rustmixer --features clap-plugins,ipc-api

exit $status
