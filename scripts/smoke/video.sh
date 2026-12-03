#!/bin/sh
# Smoke test, no root needed: a video input's reservation end to end. In
# a user and network namespace, two daemons on the two ends of a veth
# pair, both showing only pinned devices, so neither's controller runs,
# and a stand-in for gptpd giving both one gPTP time: the first with an
# entity of one audio output, the talker, the second with an entity of
# one video input. A client of the second's app socket binds the video
# input to the talker, as a controller's CONNECT_RX would, and checks
# that the input listens, that its Listener Ready starts the talker, that
# listening woke the app its `wake` names, once, and that the binding
# reads back and is kept in the configuration; then
# unbinds it, and checks that the talker stops and no binding stays. The
# talker sends audio, which the input's counting leaves out; unit tests
# count video frames.
#
# Then a video output's stream, as an app sends one: the first entity
# also has a video output, the second a video input that dumps to a
# folder. A client binds the dump input to the video output, waits until
# the first's status says a listener is ready, which wakes the app the
# output's `wake` names, sends H.264 pictures as the status says the
# stream is reserved, unbinds, and checks the dump holds them byte for
# byte, and with ffprobe there, that its MP4 has each at its time. No
# PipeWire runs.
#
#   scripts/smoke/video.sh [target folder]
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
# systemctl says what it was asked, so the input's wake shows.
printf '#!/bin/sh\necho "$*" >>%s/systemctl.log\nexit 0\n' "$work" >"$work/stub/systemctl"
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
camera=$(entity v0 1)

cat >"$work/config/avb-endpointd/v0.toml" <<EOF
destinations = "pinned"

[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Camera"

[[endpoint.stream]]
direction = "out"
name = "Out"
channels = 2
audio = "silence"

[[endpoint.stream]]
direction = "out"
name = "Video"
channels = 0
video = true
wake = "unit:smoke-send.service"
EOF
cat >"$work/config/avb-endpointd/v1.toml" <<EOF
destinations = "pinned"

[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Viewer"

[[endpoint.stream]]
direction = "in"
name = "Video"
channels = 0
video = true
wake = "unit:smoke-wake.service"

[[endpoint.stream]]
direction = "in"
name = "Dump"
channels = 0
video = true
dump = "$work/dump"
dump_raw = true
dump_limit_mb = 1
EOF

"$target/examples/fake_gptpd" /run/gptpd v0 v1 &
gptpd=$!
"$bin" --interface v0 >"$work/v0.log" 2>&1 &
first=$!
"$bin" --interface v1 >"$work/v1.log" 2>&1 &
second=$!

"$target/examples/video_bind" "$work/run/avb-endpointd" "$camera" "$work/config/avb-endpointd" \
    >"$work/check.log" 2>&1
failed=$?
if [ "$failed" -eq 0 ]; then
    "$target/examples/video_send" "$work/run/avb-endpointd" "$camera" "$work/dump" \
        >>"$work/check.log" 2>&1
    failed=$?
fi
# Unbound, no binding stays in the configuration.
sleep 1
if grep -q '^bound' "$work/config/avb-endpointd/v1.toml"; then
    echo "FAIL: v1's configuration still has a binding:"
    grep '^bound' "$work/config/avb-endpointd/v1.toml"
    failed=1
fi
if ! grep -qF "Video: listening to" "$work/v1.log"; then
    echo "FAIL: v1's log has no \"Video: listening to\""
    failed=1
fi
# Listening woke the app the input names, once.
if [ "$(grep -c -- '--user start --no-block smoke-wake.service' "$work/systemctl.log")" != 1 ]; then
    echo "FAIL: the input's wake did not start smoke-wake.service once:"
    cat "$work/systemctl.log"
    failed=1
fi
if ! grep -qF "Video: waking unit:smoke-wake.service" "$work/v1.log"; then
    echo "FAIL: v1's log has no \"Video: waking unit:smoke-wake.service\""
    failed=1
fi
# The video output's first listener woke the app that sends it, once.
if [ "$(grep -c -- '--user start --no-block smoke-send.service' "$work/systemctl.log")" != 1 ]; then
    echo "FAIL: the video output's wake did not start smoke-send.service once:"
    cat "$work/systemctl.log"
    failed=1
fi
for line in "Video: a listener is ready; its app sends" "Video: no listener ready; its app stops"; do
    if ! grep -qF "$line" "$work/v0.log"; then
        echo "FAIL: v0's log has no \"$line\""
        failed=1
    fi
done
if ! grep -qF "Dump: listening to" "$work/v1.log"; then
    echo "FAIL: v1's log has no \"Dump: listening to\""
    failed=1
fi
if grep -qF "could not listen" "$work/v1.log"; then
    echo "FAIL: v1 could not listen:"
    grep -F "could not listen" "$work/v1.log"
    failed=1
fi

kill "$first" "$second"
wait "$first"
wait "$second"
kill "$gptpd"
cat "$work/check.log"
if [ "$failed" -ne 0 ]; then
    for log in v0 v1; do
        echo "== $log"
        cat "$work/$log.log"
    done
    exit 1
fi
echo "== v0's log"
grep -E 'Video' "$work/v0.log"
echo "== v1's log"
grep -E 'Video|Dump' "$work/v1.log"
echo "ok: a video input bound, reserved its stream so the talker streamed, and unbound;"
echo "ok: a video output's listener woke its app, and the pictures it sent were dumped whole"
