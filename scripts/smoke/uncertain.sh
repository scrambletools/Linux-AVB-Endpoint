#!/bin/sh
# Smoke test, no root needed: the tu bit, that a stream's timestamps may
# be off (AVB Core 2.3), on the wire. In a user and network namespace,
# two daemons on the two ends of a veth pair and a stand-in for gptpd:
# the first's output streams to the second's input. The stand-in stops
# for 3 s and comes back, and a capture checks that the frames have the
# bit clear before, set once its last record is too old, and clear again
# no sooner than 250 ms after gPTP time is back; and that the stream ran
# on throughout. No PipeWire runs.
#
#   scripts/smoke/uncertain.sh [target folder]
#
# Needs unshare, ip and python3. Build first, with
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
# The stand-in's records, whether or not the host has gptpd's folder.
mount -t tmpfs tmpfs /run
mkdir /run/gptpd
ip link add v0 type veth peer name v1
ip link set v0 up && ip link set v1 up
export XDG_CONFIG_HOME=$work/config XDG_RUNTIME_DIR=$work/run XDG_DATA_HOME=$work/data
export DBUS_SESSION_BUS_ADDRESS=disabled:
export PATH=$work/stub:$PATH

talker=$(awk -F: '{ printf "0x%s%s%sff01%s%s%s\n", $1, $2, $3, $4, $5, $6 }' /sys/class/net/v0/address)
cat >"$work/config/avb-endpointd/v0.toml" <<EOF
destinations = "pinned"

[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Talker"

[[endpoint.stream]]
direction = "out"
name = "Out"
channels = 2
audio = "silence"
EOF
cat >"$work/config/avb-endpointd/v1.toml" <<EOF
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
bound = "$talker:0"
EOF
cat >"$work/capture.py" <<'EOF'
import socket, subprocess, sys, time

fake, clock = sys.argv[1:], time.monotonic
wire = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
wire.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1 << 22)
wire.bind(("v1", 0))
wire.settimeout(0.05)


def bit():
    """The tu bit of the next frame if it is AAF, else None."""
    try:
        frame = wire.recv(2048)
    except socket.timeout:
        return None
    # The kernel may have taken the VLAN tag off.
    at = 18 if frame[12:14] == b"\x81\x00" else 14
    if frame[at - 2 : at] != b"\x22\xf0" or frame[at] != 0x02:
        return None
    return frame[at + 3] & 1


changes, last, seen, gap, quiet = [], None, 0, 0.0, None
gptpd = subprocess.Popen(fake)
start = clock()
stopped = back = None
while True:
    got, now = bit(), clock()
    if got is not None:
        if stopped:
            gap = max(gap, now - quiet)
        quiet, seen = now, seen + 1
        if got != last:
            changes.append((now, got))
            last = got
    if stopped is None and seen > 8000 and last == 0:
        gptpd.kill()
        gptpd.wait()
        stopped = clock()
    elif stopped and back is None and now - stopped > 3:
        gptpd = subprocess.Popen(fake)
        back = clock()
    if (back and now - back > 2) or now - start > 40:
        break
gptpd.kill()
if not back:
    sys.exit(f"FAIL: no steady stream in 40 s: {seen} frames, {changes}")
after = [(at - stopped, bit) for at, bit in changes if at > stopped]
back -= stopped
print("seconds after gPTP time went, the bit:", [(round(at, 3), bit) for at, bit in after])
print(f"gPTP time was back at {back:.3f} s; the longest gap was {gap * 1000:.1f} ms")
if [bit for _, bit in after] != [1, 0]:
    sys.exit("FAIL: the bit was not set once and cleared once")
if not 0.5 < after[0][0] < 1.5:
    sys.exit("FAIL: it was not set as the last record grew old")
if not 0.25 <= after[1][0] - back < 0.6:
    sys.exit("FAIL: it was not cleared 250 ms after gPTP time was back")
if gap > 0.1:
    sys.exit("FAIL: the stream stopped meanwhile")
EOF

"$bin" --interface v0 >"$work/v0.log" 2>&1 &
first=$!
"$bin" --interface v1 >"$work/v1.log" 2>&1 &
second=$!
python3 -I "$work/capture.py" "$target/examples/fake_gptpd" /run/gptpd v0 v1
failed=$?
kill "$first" "$second"
wait "$first"
wait "$second"
if [ "$failed" -ne 0 ]; then
    for log in v0 v1; do
        echo "== $log"
        cat "$work/$log.log"
    done
    exit 1
fi
grep -E 'Out: ' "$work/v0.log"
echo "ok: the frames said their timestamps may be off while gPTP time was away, and 250 ms on"
