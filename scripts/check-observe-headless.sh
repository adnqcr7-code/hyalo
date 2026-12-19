#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The coherent observation (compositor/src/ipc/observe.rs, #959 H1) against a private
# software Hyalo in a headless cage, its own bus and runtime: observe-check.py. Not a CI job.
#   HYALO_BIN=… NK_WIDGETS_BIN=…/examples/layer-probe scripts/check-observe-headless.sh
# Needs nk-wayland's layer-probe and token-target examples built side by side, and the
# toolkit's widgets-demo harness — both from the veltrix monorepo, so from the standalone
# Hyalo repo this refuses up front unless NK_WIDGETS_BIN and NK_CHECK_HEADLESS point at
# a toolkit checkout's builds.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hyalo=$(cd "$here/.." && pwd)
repo=$(cd "$hyalo/.." && pwd)
export HYALO_BIN=${HYALO_BIN:-$hyalo/target/release/veltrix-hyalo}
export NK_WIDGETS_BIN=${NK_WIDGETS_BIN:-$repo/toolkit/target/debug/examples/layer-probe}
export NK_SETTINGS_DATA=${NK_SETTINGS_DATA:-/usr/share/veltrix/settings-data}
export NK_WIDGETS_LOG=${NK_WIDGETS_LOG:-$hyalo/target/observe-evidence-$(date +%s)}
check_headless=${NK_CHECK_HEADLESS:-$repo/toolkit/widgets-demo/check-headless.sh}

missing=""
[ -x "$HYALO_BIN" ] || missing="$missing
  HYALO_BIN=$HYALO_BIN (build it: cargo build --release)"
[ -x "$NK_WIDGETS_BIN" ] || missing="$missing
  NK_WIDGETS_BIN=$NK_WIDGETS_BIN (nk-wayland's layer-probe example, from the veltrix toolkit)"
[ -x "$check_headless" ] || missing="$missing
  $check_headless (the toolkit's widgets-demo harness; override with NK_CHECK_HEADLESS)"
[ -d "$NK_SETTINGS_DATA" ] || missing="$missing
  NK_SETTINGS_DATA=$NK_SETTINGS_DATA"
command -v bwrap >/dev/null || missing="$missing
  bwrap (bubblewrap) on PATH"
if [ -n "$missing" ]; then
    echo "Cannot run the observe check; missing:$missing" >&2
    echo "Nothing was started." >&2
    exit 1
fi

# No lock client here: a lock is Hyalo's own guard. A short usage idle (test channel only).
export HYALO_LOCK_RELAUNCH=true HYALO_TEST_USAGE_IDLE_MS=${HYALO_TEST_USAGE_IDLE_MS:-1500}
mkdir -p "$NK_WIDGETS_LOG" "$hyalo/target/observe-runtime-tmp"
export NK_WIDGETS_CHECK=$here/observe-check.py
exec bwrap --die-with-parent --unshare-pid --bind / / --dev-bind /dev /dev --proc /proc \
    --tmpfs "/run/user/$(id -u)" \
    --setenv TMPDIR "$hyalo/target/observe-runtime-tmp" \
    --setenv LIBGL_ALWAYS_SOFTWARE 1 --setenv WLR_RENDERER pixman \
    "$check_headless"
