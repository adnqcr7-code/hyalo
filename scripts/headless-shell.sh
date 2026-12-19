#!/bin/sh
# Hyalo in a headless cage with the REAL shell (sealed off, see sandboxed-shell.sh) as its
# client; a screenshot after N seconds.
#   scripts/headless-shell.sh <out.png> <seconds>
# HYALO_EXTRA: another client command started first (e.g. a window to sit behind the glass).
set -eu
if [ $# -ne 2 ]; then
    echo "Usage: $0 <out.png> <seconds>" >&2
    exit 2
fi
here=$(dirname "$(realpath "$0")")
# Paths travel in the environment, not spliced into the client command string:
# a space or quote in either cannot break the command Hyalo runs with sh -c.
# HYALO_EXTRA is a command by design, so it stays inline.
export HYALO_SHELL_BIN=$here/sandboxed-shell.sh
export HYALO_SHELL_LOG=${HYALO_SHELL_LOG:-/tmp/veltrix-hyalo-shell.log}
client='"$HYALO_SHELL_BIN" >"$HYALO_SHELL_LOG" 2>&1'
if [ -n "${HYALO_EXTRA:-}" ]; then
    client="$HYALO_EXTRA & $client"
fi
exec "$here/headless-shot.sh" "$1" "$2" "$client"
