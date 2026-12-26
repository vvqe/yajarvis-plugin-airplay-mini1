#!/bin/bash
# AirPlay 2 целиком: приёмник и отправитель в разных сетевых пространствах, без root и без звука.
# Использование: tests/e2e.sh <каталог результатов>
set -eu
cd "$(dirname "$0")/.."; export OUT=$(realpath "$1"); rm -f "$OUT"/fake.* "$OUT"/*.log
export BIN=$PWD/target/release/airplay FAKE=$PWD/tests/fake-aplay
export TEST=$(cargo test --no-run --message-format json 2>/dev/null | python3 -I -c 'import sys,json
for l in sys.stdin:
    d=json.loads(l)
    if d.get("executable") and d.get("profile",{}).get("test"): print(d["executable"])')
export AAC=$OUT/test.aac FAKE_OUT=$OUT/fake
# Щелчок в начале каждой секунды + тон 440 Гц.
ffmpeg -v error -y -f lavfi -i "aevalsrc='0.2*sin(2*PI*440*t)+0.7*lt(mod(t,1),0.002)*sin(2*PI*3000*t)':s=44100:d=20" -ac 2 -c:a aac -b:a 256k -f adts "$AAC"
unshare -rn bash -c '
ip link set lo up
(cd "$OUT" && NO_MDNS=1 exec "$BIN" --standalone 2 Тест "$FAKE" 2>recv.log) & R=$!
unshare -n sleep 30 & N=$!
sleep .5; ip link add name va type veth peer name vb; ip link set dev vb netns $N
ip addr add 10.9.0.1/24 dev va; ip link set dev va up
nsenter -t $N -n sh -c "ip link set lo up; ip addr add 10.9.0.2/24 dev vb; ip link set dev vb up"
sleep 1
TARGET=10.9.0.1:7000 nsenter -t $N -n "$TEST" --ignored --nocapture --exact sender::airplay2_sender >"$OUT/send.log" 2>&1 || echo "отправитель упал"
sleep 3; kill $R $N 2>/dev/null; wait 2>/dev/null; true'
grep -E 'FIRST|PAUSE|RESUME|panicked|test result' "$OUT/send.log"; tail -25 "$OUT/recv.log"; ls "$OUT"
