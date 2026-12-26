#!/bin/bash
# tests/pyatv.sh <1|2> <каталог> <python с pyatv>
set -eu
cd "$(dirname "$0")/.."; export V=$1 OUT=$(realpath -m "$2") PY=$3; mkdir -p "$OUT"; rm -f "$OUT"/fake.*
export BIN=$PWD/target/release/airplay FAKE=$PWD/tests/fake-aplay SRC=$PWD/tests/pyatv_send.py FAKE_OUT=$OUT/fake
export PORT=7000 FEATURES=${FEATURES:-}
ffmpeg -v error -y -f lavfi -i "aevalsrc='0.2*sin(2*PI*440*t)+0.7*lt(mod(t,1),0.002)*sin(2*PI*3000*t)':s=44100:d=6" -ac 2 "$OUT/test.wav"
unshare -rn bash -c 'ip link set lo up
(cd "$OUT"; NO_MDNS=1 exec "$BIN" --standalone $V Тест "$FAKE" 2>recv.log) & R=$!
sleep 1; timeout 25 "$PY" "$SRC" $V $PORT "$OUT/test.wav" >"$OUT/send.log" 2>&1 || echo упал; sleep 3; kill $R; wait 2>/dev/null; true'
tail -6 "$OUT/send.log"; tail -22 "$OUT/recv.log"
python3 -I - "$OUT" <<'P'
import sys,glob,array,os
for p in sorted(glob.glob(sys.argv[1]+"/fake.*.pcm")):
    a=array.array('h',open(p,'rb').read())[::2]; c=[];i=0;m=max(map(abs,a),default=0)*.6
    while i<len(a):
        if abs(a[i])>m: c.append(i/48000); i+=9600
        else: i+=1
    print(os.path.basename(p),f"{len(a)/48000:.2f} с, щелчки",[round(x,4) for x in c],"пик",round(m/.6),"xrun" if os.path.exists(p[:-3]+"xrun") else "")
P
