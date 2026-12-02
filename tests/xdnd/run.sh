#!/bin/sh
# Runs the XDND drag fixture on the bytecode VM, the JIT, a debug native
# build, and a release native build, each against a private X server
# (Xvfb, or Xephyr nested in the current display), and checks every tier
# reports the drop.
set -e
# No session bus: with none named, the first D-Bus client would autolaunch one
# that outlives the run and holds the captured output open.
export DBUS_SESSION_BUS_ADDRESS=disabled:
cd "$(dirname "$0")"
GOS=${GOS:-gos}
export SDL_VIDEO_DRIVER=x11
# The server picks a free display and writes its number once it accepts
# connections, so a server another program runs is never used by mistake.
scratch=$(mktemp -d)
mkfifo "$scratch/display"
if command -v Xvfb >/dev/null 2>&1; then
    Xvfb -displayfd 3 -screen 0 900x400x24 3>"$scratch/display" >/dev/null 2>&1 &
elif command -v Xephyr >/dev/null 2>&1 && [ -n "$DISPLAY" ]; then
    Xephyr -displayfd 3 -screen 900x400 -ac 3>"$scratch/display" >/dev/null 2>&1 &
else
    echo "xdnd: needs Xvfb, or Xephyr and a display" >&2
    exit 1
fi
server=$!
trap 'kill "$server" 2>/dev/null; rm -rf "$scratch"' EXIT
read -r number <"$scratch/display" || true
if [ -z "$number" ]; then
    echo "xdnd: the X server did not start" >&2
    exit 1
fi
export DISPLAY=":$number"
"$GOS" build . >/dev/null
"$GOS" build --release . >/dev/null
status=0
check() {
    label=$1
    shift
    if out=$(timeout -k 5 30 "$@" 2>&1) && echo "$out" | grep -q "^dropped: hello drag$" && echo "$out" | grep -q "^finished: Some(Copy)$"; then
        echo "  ok    $label"
    else
        echo "  FAIL  $label"
        echo "$out" | sed 's/^/        /'
        status=1
    fi
}
check vm env GOS_JIT=0 "$GOS" run .
check jit env GOS_JIT=1 GOSSAMER_JIT_THRESHOLD=1 "$GOS" run .
check debug ./target/debug/windowing-xdnd
check release ./target/release/windowing-xdnd
exit $status
