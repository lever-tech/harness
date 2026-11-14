#!/bin/sh
# run.sh NAME CONFIG PAGE_BG PAGE_FG : shoots the standard walk under one config.
set -e
cd /tmp/lhs.FdBk/shot
lh=/Users/max/.local/share/worktrees/harness-d7f59c90/overhaul-spine/target/debug/lh
python3 fake2.py 18432 >/dev/null 2>&1 &
fake=$!
sleep 0.4
state=$(mktemp -d /tmp/lhs.FdBk/shot/st.XXXXXX)
trap 'kill $fake; ps -axo pid,command | awk -v s="$(basename "$state")" '"'"'index($0, "/shot/" s " ") {print $1}'"'"' | xargs kill 2>/dev/null; rm -rf "$state"' EXIT
steps=${STEPS:-'[("reply","explain the retry loop\r",2.5),("calls","use a tool\r",3.0),("menu","\x1b",0.5)]'}
$PY shot.py "$1" "$3" "$4" "$lh" "$steps" --config "$2" --state-dir "$state"
chrome="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
for step in ${SHOTS:-start reply calls menu}; do
  "$chrome" --headless --disable-gpu --hide-scrollbars --screenshot="$1-$step.png" --window-size=${WIN:-900,830} "file:///tmp/lhs.FdBk/shot/$1-$step.html" >/dev/null 2>&1
done
ls $1-*.png
