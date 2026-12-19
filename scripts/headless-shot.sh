#!/bin/sh
# Hyalo, in a window, inside a headless cage — nothing appears on the live desktop, and the
# GPU is the real one — with a client inside Hyalo; a screenshot of cage's output after N s.
#
#   scripts/headless-shot.sh <out.png> <seconds> <client command>
#
# HYALO_ACTIONS='echo "click X Y" >$HYALO_CONTROL; sleep 1' runs before the screenshot
# (verbs in compositor/src/control.rs). HYALO_BIN overrides the binary (default: release).
# HYALO_LOG gets Hyalo's own log (default: next to the screenshot).
# Exits non-zero unless a non-empty screenshot was actually written: a grim/cage/Hyalo
# failure, or a failing HYALO_ACTIONS, is an error, never a quiet success.
set -eu
if [ $# -lt 3 ]; then
    echo "Usage: $0 <out.png> <seconds> <client command>" >&2
    exit 2
fi
out=$(realpath -m "$1"); secs=$2; shift 2
case $secs in
    ''|*[!0-9.]*|.*|*.*.*)
        echo "seconds must be a positive number, got: $secs" >&2; exit 2 ;;
esac
here=$(dirname "$(realpath "$0")")
bin=${HYALO_BIN:-$here/../target/release/veltrix-hyalo}
if [ ! -x "$bin" ]; then
    echo "No Hyalo binary at $bin — build it first (cargo build --release) or set HYALO_BIN." >&2
    exit 1
fi
bin=$(realpath "$bin")
log=${HYALO_LOG:-${out%.png}.log}
client=$*

# One private directory for the inner script, the control FIFO and the settings
# file: mktemp -d creates it atomically, so no predictable-name race (mktemp -u
# only invents a name and leaves creating it to whoever gets there first).
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
fifo=$tmp/control
mkfifo "$fifo"
inner=$tmp/inner.sh

# Everything the inner script needs arrives through the environment, and the
# heredoc is quoted: no path or command is ever spliced into shell source, so
# spaces, quotes or $ in them cannot break out or be mangled.
export SHOT_BIN=$bin SHOT_CLIENT=$client SHOT_LOG=$log SHOT_OUT=$out SHOT_SECS=$secs
export HYALO_CONTROL=$fifo
# A config of its own, so a user's ~/.config/veltrix/hyalo.toml does not leak into a test —
# and a settings layer of its own, so what the shell sets in a test never reaches the real
# ~/.config/veltrix/hyalo-settings.toml (the preview session's).
export HYALO_CONFIG=${HYALO_CONFIG:-/dev/null}
export HYALO_SETTINGS=${HYALO_SETTINGS:-$tmp/hyalo-settings.toml}
cat > "$inner" <<'INNER'
#!/bin/sh
set -u
"$SHOT_BIN" --winit -c "$SHOT_CLIENT" >"$SHOT_LOG" 2>&1 &
pid=$!
sleep "$SHOT_SECS"
rc=0
if ! kill -0 "$pid" 2>/dev/null; then
    echo "Hyalo exited before the screenshot; its log is $SHOT_LOG" >&2
    rc=1
else
    if [ -n "${HYALO_ACTIONS:-}" ]; then
        sh -c "$HYALO_ACTIONS" || rc=$?
    fi
    grim "$SHOT_OUT" || rc=$?
    kill "$pid" 2>/dev/null
fi
wait "$pid" 2>/dev/null
exit "$rc"
INNER
chmod +x "$inner"

# A stale screenshot from an earlier run must not pass for this run's.
rm -f "$out"
cage_log=$tmp/cage.log
rc=0
env -u DISPLAY WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 cage -- "$inner" \
    >"$cage_log" 2>&1 || rc=$?
grep -v -E 'EGL|GLES|extensions' "$cage_log" || true
if [ "$rc" -ne 0 ]; then
    echo "headless-shot failed (cage/inner exited $rc); Hyalo's log is $log" >&2
    exit "$rc"
fi
if [ ! -s "$out" ]; then
    echo "headless-shot produced no screenshot at $out; Hyalo's log is $log" >&2
    exit 1
fi
echo "$out"
