#!/bin/sh
# Smoke test, no root needed: a stream whose audio device won't open
# says so. In a user and network namespace, two daemons on the two ends
# of a veth pair, bound to each other at start, and a stand-in for gptpd
# giving both one gPTP time. The first's output reads, and its input
# plays to, audio devices of names no computer has; the second's streams
# are rings. Each of the first's streams starts as its listener or
# talker comes, its device not opening: the output sends silence and the
# input plays nowhere, the log says so once each, and the status gives
# each stream's `audio_error` while it streams or listens. The second's
# streams have none. No PipeWire runs, so nothing can reach the
# computer's own sound.
#
#   scripts/smoke/audio-error.sh [target folder]
#
# Needs unshare and ip. Build first, with
# `cargo build -p avb-endpointd --features daemon --bin avb-endpointd
# --examples`.
set -u
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

if [ "${1:-}" != "--inside" ]; then
    target=$(cd "${1:-$root/target/debug}" && pwd)
    unshare -rnm sh "$0" --inside "$target"
    exit $?
fi

target=$2
bin=$target/avb-endpointd
mount -t tmpfs tmpfs /mnt
work=/mnt
mkdir -p "$work/stub" "$work/data/avb-endpointd/models" "$work/config/avb-endpointd" "$work/run"
chmod 700 "$work/run"
printf '#!/bin/sh\nexit 0\n' >"$work/stub/systemctl"
# No real-time threads: RealtimeKit, which avb-stream asks through
# busctl, would raise a stream thread over the computer's own audio.
printf '#!/bin/sh\nexit 1\n' >"$work/stub/busctl"
chmod +x "$work/stub/systemctl" "$work/stub/busctl"
cp "$root"/packaging/linux/models/* "$work/data/avb-endpointd/models/"
mount -t sysfs sysfs /sys
# The stand-in's records, over the host's gptpd folder, here only.
mount -t tmpfs tmpfs /run/gptpd
ip link add v0 type veth peer name v1
ip link set v0 up && ip link set v1 up
export XDG_CONFIG_HOME=$work/config XDG_RUNTIME_DIR=$work/run XDG_DATA_HOME=$work/data
export DBUS_SESSION_BUS_ADDRESS=disabled:
export PATH=$work/stub:$PATH

# Entity IDs as the daemon makes them: the address with ff and the
# instance between its halves.
entity() {
    awk -F: -v instance="$2" '{ printf "0x%s%s%sff%02x%s%s%s\n", $1, $2, $3, instance, $4, $5, $6 }' \
        "/sys/class/net/$1/address"
}
app=$(entity v0 1)
room=$(entity v1 1)
cat >"$work/config/avb-endpointd/v0.toml" <<EOF
[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "App"

[[endpoint.stream]]
direction = "out"
name = "Say"
channels = 2
audio = "No such microphone"

[[endpoint.stream]]
direction = "in"
name = "Hear"
channels = 2
audio = "No such speaker"
bound = "$room:0"
EOF
cat >"$work/config/avb-endpointd/v1.toml" <<EOF
[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Room"

[[endpoint.stream]]
direction = "in"
name = "Speaker"
channels = 2
audio = "ring"
bound = "$app:0"

[[endpoint.stream]]
direction = "out"
name = "Mic"
channels = 2
audio = "ring"
EOF

"$target/examples/fake_gptpd" /run/gptpd v0 v1 &
gptpd=$!
"$bin" --interface v0 >"$work/v0.log" 2>&1 &
first=$!
"$bin" --interface v1 >"$work/v1.log" 2>&1 &
second=$!

status=$work/run/avb-endpointd/v0.toml
# Both streams run, each with its device's error, within 30 s; the status
# is written every 2 s.
for i in $(seq 1 60); do
    [ "$(grep -c '^audio_error = ' "$status" 2>/dev/null)" = 2 ] && break
    sleep 0.5
done

failed=0
for line in "App Say: " "App Hear: "; do
    case $line in
    *Say*) end=", sending silence" ;;
    *) end=", playing nowhere" ;;
    esac
    count=$(grep -F "$line" "$work/v0.log" | grep -cF "$end")
    if [ "$count" != 1 ]; then
        echo "FAIL: v0's log says \"$line...$end\" $count times, not once"
        failed=1
    fi
done
# Each of v0's streams, as the status gives it, from its direction to its
# error: out streaming and in listening, both with one.
python3 -I - "$status" <<'EOF' || failed=1
import sys, tomllib
status = tomllib.load(open(sys.argv[1], "rb"))
streams = next(e for e in status["endpoint"] if e["name"] == "App")["stream"]
want = {("out", "Say"): "streaming", ("in", "Hear"): "listening"}
bad = False
for stream in streams:
    key = (stream["direction"], stream["name"])
    if key not in want:
        continue
    if stream["state"] != want[key] or not stream.get("audio_error"):
        print(f"FAIL: v0's {key[1]} is {stream['state']}, audio_error {stream.get('audio_error')!r}")
        bad = True
    else:
        print(f"ok: v0's {key[1]} {stream['state']}, audio_error {stream['audio_error']!r}")
    want.pop(key)
if want:
    print(f"FAIL: v0's status has no {sorted(want)}")
    bad = True
sys.exit(1 if bad else 0)
EOF
if grep -q '^audio_error' "$work/run/avb-endpointd/v1.toml"; then
    echo "FAIL: v1's ring streams have an audio_error:"
    grep '^audio_error' "$work/run/avb-endpointd/v1.toml"
    failed=1
fi

kill "$first" "$second"
wait "$first"
wait "$second"
kill "$gptpd"
if [ "$failed" -ne 0 ]; then
    for log in v0 v1; do
        echo "== $log"; cat "$work/$log.log"
    done
    echo "== $status"; cat "$status"
    exit 1
fi
echo "== v0's log"; grep -E 'silence|nowhere|listening|bound' "$work/v0.log"
echo "ok: streams whose devices would not open went on, said so once, and gave each its audio_error"
