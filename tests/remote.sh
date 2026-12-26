#!/bin/bash
# tests/remote.sh <каталог> <python с pyatv>: пульт подключается посреди музыки и не должен её прервать
set -u
cd "$(dirname "$0")/.."; export OUT=$(realpath -m "$1") PY=$2 BIN=$PWD/target/release/airplay FAKE=$PWD/tests/fake-aplay SRC=$PWD/tests/pyatv_send.py
export FEATURES=${FEATURES:-0x401BC200,0x1C340} FAKE_OUT=$OUT/fake ICON="HomePod mini"
mkdir -p "$OUT"; rm -f "$OUT"/fake.*
ffmpeg -v error -y -f lavfi -i "aevalsrc='0.2*sin(2*PI*440*t)':s=44100:d=6" -ac 2 "$OUT/test.wav"
unshare -rn bash -c 'ip link set lo up; cd "$OUT"
NO_MDNS=1 "$BIN" --standalone 2 T "$FAKE" 2>recv.log & R=$!
sleep 1
"$PY" "$SRC" 2 7000 test.wav >send.log 2>&1 & A=$!
sleep 3
MODEL=AudioAccessory5,1 timeout 12 "$PY" "$SRC" 2 7000 test.wav >rc.log 2>&1
wait $A; echo "музыка: код $?"; sleep 1; kill $R'
grep -E 'SETUP|TEARDOWN' "$OUT/recv.log"; tail -1 "$OUT/rc.log"; du -b "$OUT"/fake.*.pcm
