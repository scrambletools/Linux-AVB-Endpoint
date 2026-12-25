#!/bin/sh
# Smoke test, no root needed: a binding and its stream over restarts (AVB
# Core 4.1, 4.3). In a user and network namespace, two daemons on the two
# ends of a veth pair and a stand-in for gptpd: the first with two
# outputs, the second with an input bound to the later one. It checks
# that the second keeps the stream's ID with the binding; that started
# again it listens although the talker answers no probe, ACMP from it
# being dropped; and that the output keeps its stream ID with the earlier
# output gone, the input listening to it again. No PipeWire runs.
#
#   scripts/smoke/restart.sh [target folder]
#
# Needs unshare, ip and tc. Build first, with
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
printf '#!/bin/sh\nexit 1\n' >"$work/stub/busctl"
chmod +x "$work/stub/systemctl" "$work/stub/busctl"
cp "$root"/packaging/linux/models/* "$work/data/avb-endpointd/models/"
mount -t sysfs sysfs /sys
mount -t tmpfs tmpfs /run/gptpd
ip link add v0 type veth peer name v1
ip link set v0 up && ip link set v1 up
export XDG_CONFIG_HOME=$work/config XDG_RUNTIME_DIR=$work/run XDG_DATA_HOME=$work/data
export DBUS_SESSION_BUS_ADDRESS=disabled:
export PATH=$work/stub:$PATH:/usr/sbin:/sbin

entity() {
    awk -F: -v instance="$2" '{ printf "0x%s%s%sff%02x%s%s%s\n", $1, $2, $3, instance, $4, $5, $6 }' \
        "/sys/class/net/$1/address"
}
talker=$(entity v0 1)
v0=$work/config/avb-endpointd/v0.toml
v1=$work/config/avb-endpointd/v1.toml
cat >"$v0" <<EOF
destinations = "pinned"

[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Talker"

[[endpoint.stream]]
direction = "out"
name = "First"
channels = 2
audio = "silence"

[[endpoint.stream]]
direction = "out"
name = "Second"
channels = 2
audio = "silence"
EOF
cat >"$v1" <<EOF
destinations = "pinned"

[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Listener"

[[endpoint.stream]]
direction = "in"
name = "In"
channels = 2
audio = "discard"
bound = "$talker:1"
EOF

failed=0
fail() {
    echo "FAIL: $1"
    failed=1
}
# Waits until $2 is in $1, $3 s at most.
await() {
    tries=$(($3 * 5))
    while [ "$tries" -gt 0 ]; do
        grep -qF "$2" "$1" 2>/dev/null && return 0
        sleep 0.2
        tries=$((tries - 1))
    done
    return 1
}

"$target/examples/fake_gptpd" /run/gptpd v0 v1 &
gptpd=$!
"$bin" --interface v0 >"$work/v0.log" 2>&1 &
first=$!
"$bin" --interface v1 >"$work/v1.log" 2>&1 &
second=$!
await "$work/v1.log" "In: listening to" 30 || fail "the input never listened"
sleep 1
stream=$(sed -n 's/^bound_stream = "[^ ]* \(0x[0-9a-f]*\)"$/\1/p' "$v1")
[ -n "$stream" ] || fail "v1's configuration has no bound_stream"
[ "$(grep -c '^stream_number = ' "$v0")" -ge 2 ] || fail "v0's configuration has no stream numbers"

# The talker answers no probe from here on.
kill "$second"
wait "$second"
tc qdisc add dev v0 clsact &&
    tc filter add dev v0 egress protocol 0x22f0 u32 match u8 0xfc 0xff at 0 action drop ||
    fail "could not drop the talker's ACMP"
"$bin" --interface v1 >"$work/v1-again.log" 2>&1 &
second=$!
await "$work/v1-again.log" "In: listening to" 30 || fail "started again, the input never listened"
grep -qF "found stream $stream" "$work/v1-again.log" || fail "it did not find $stream"

# Without its first output, the talker's second keeps its stream ID.
kill "$first"
wait "$first"
awk '/^\[\[endpoint\.stream\]\]/ { if (block !~ /name = "First"/) printf "%s", block; block = "" }
     { block = block $0 "\n" }
     END { if (block !~ /name = "First"/) printf "%s", block }' "$v0" >"$work/v0.toml"
cat "$work/v0.toml" >"$v0"
grep -q 'name = "First"' "$v0" && fail "the first output is still there"
before=$(grep -c "In: listening to" "$work/v1-again.log")
"$bin" --interface v0 >"$work/v0-again.log" 2>&1 &
first=$!
tries=150
while [ "$tries" -gt 0 ] && [ "$(grep -c "In: listening to" "$work/v1-again.log")" -le "$before" ]; do
    sleep 0.2
    tries=$((tries - 1))
done
[ "$tries" -gt 0 ] || fail "the input did not listen to the second output again"
[ "$(tc -s filter show dev v0 egress | sed -n 's/.*(dropped \([0-9]*\),.*/\1/p' | head -1)" != 0 ] ||
    fail "no ACMP was dropped, so nothing was tried"

kill "$first" "$second"
wait "$first"
wait "$second"
kill "$gptpd"
if [ "$failed" -ne 0 ]; then
    for log in v0 v1 v1-again v0-again; do
        echo "== $log"
        cat "$work/$log.log"
    done
    cat "$v0" "$v1"
    tc -s filter show dev v0 egress
    exit 1
fi
grep -E 'In: ' "$work/v1-again.log"
echo "ok: the binding kept stream $stream over a restart, with no probe answered;"
echo "ok: and the talker's output kept it with the output before it gone"
