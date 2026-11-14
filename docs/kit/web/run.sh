#!/bin/sh
# run.sh NAME CONFIG STEPS_JSON [WAIT_S] [WIDTH,HEIGHT]: the page of the debug
# build's `lh serve`, against the fake provider, as NAME.png.
#
# STEPS_JSON is [[after_ms, "text or \r \x1b"], ...]: keys the page is given.
# CONFIG is one of ../shot/*.yaml (they name the fake provider's port 18432).
# Redirect this script's output to a file; never pipe it (its background
# children hold the pipe and the call hangs).
set -e
here=$(cd "$(dirname "$0")" && pwd)
cd "$here"
lh=/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-spine/target/debug/lh
state=$(mktemp -d "${TMPDIR:-/tmp}/lhweb.XXXXXX")
python3 ../shot/fake2.py 18432 >/dev/null 2>&1 & fake=$!
"$lh" serve --state-dir "$state" --config "$2" --listen 127.0.0.1:18555 > "$state/out" 2>&1 & serve=$!
sleep 1.2
url=$(head -1 "$state/out")
python3 proxy.py 18556 "http://127.0.0.1:18555" "$3" "${4:-6}" >/dev/null 2>&1 &
name=$(basename "$state")
cleanup() {
    kill $fake $serve 2>/dev/null || true
    sleep 0.3
    # `$!` of a python started through a shim is the shim: find each by what
    # it was started with. The daemon `lh serve` started names the state.
    left=$(ps -axo pid,command | awk -v s="$name" 'index($0, s) || index($0, "proxy.py 18556") || index($0, "fake2.py 18432") {print $1}')
    [ -z "$left" ] || kill $left 2>/dev/null || true
    rm -rf "$state"
}
trap cleanup EXIT
sleep 0.4
key=${url#http://127.0.0.1:18555}
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --disable-gpu --hide-scrollbars --screenshot="$1.png" --window-size=${5:-900,560} "http://127.0.0.1:18556$key" >/dev/null 2>"$1.err" & chrome=$!
# Chrome may stay for the stream that never ends: the picture is what is waited for.
n=0; rm -f "$1.png"
while [ ! -s "$1.png" ] && [ $n -lt 40 ]; do sleep 0.5; n=$((n + 1)); done
sleep 0.3; kill $chrome 2>/dev/null || true
ls -la "$1.png"
