#!/bin/sh
# Runs the binary suite until one run hangs; then keeps what the processes were doing.
bin=$1
out=/tmp/lhs.FdBk/hunt
rm -rf "$out"; mkdir -p "$out"
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    "$bin" > "$out/run$i.log" 2>&1 &
    pid=$!
    n=0
    while kill -0 $pid 2>/dev/null && [ $n -lt 25 ]; do sleep 1; n=$((n + 1)); done
    if kill -0 $pid 2>/dev/null; then
        echo "run $i hung"
        ps -axo pid,ppid,etime,command | awk '/overhaul-spine\/target\/debug|lh-t-/ && !/awk/' > "$out/ps.txt"
        for p in $(awk '/target\/debug\/lh / {print $1}' "$out/ps.txt"); do
            sample $p 1 -file "$out/sample.$p.txt" > /dev/null 2>&1
        done
        sample $pid 1 -file "$out/sample.test.txt" > /dev/null 2>&1
        ls /private/tmp | grep lh-t- > "$out/dirs.txt"
        exit 0
    fi
    wait $pid
    echo "run $i exit $? after ${n}s"
done
