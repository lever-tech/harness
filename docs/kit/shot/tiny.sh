#!/bin/sh
# tiny.sh COLS ROWS : the walk over the small-screen cases, as text.
n=t$1x$2
PY=$(cat py.path) COLS=$1 ROWS=$2 STEPS='[("pal","\x10",0.5),("palq","he",0.4),("help","\r",0.6),("esc1","\x1b",0.4),("ses","\x13",0.6),("esc2","\x1b",0.4),("draft","one two three four five six seven eight nine ten eleven twelve thirteen",0.5),("ask","\x15use a tool\r",3.0),("later","\x1b",0.4)]' SHOTS=' ' sh run.sh $n plain.yaml '#16171d' '#d8dae4' >/dev/null 2>&1
python3 txt.py $n-start $n-pal $n-palq $n-help $n-ses $n-draft $n-ask $n-later
