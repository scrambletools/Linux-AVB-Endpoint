#!/bin/sh
# Smoke test, no root needed: that a stream keeps to the bandwidth it
# reserves on the wire (AVB Core 3.4). In a user and network namespace,
# two daemons on the two ends of a veth pair and a stand-in for gptpd:
# the first's output streams to the second's input. The first is stopped
# again and again, for 1 ms and then for 3 ms, so that its talker wakes
# with frames due, and a capture checks that they go at the reserved
# rate rather than together: never further ahead of it than the shaper's
# 125 us of credit, with some room for the computer; that none is left
# out after 1 ms, and that some are after 3 ms, past the 2 ms transit
# time. No PipeWire runs. It wants a computer that is not busy.
#
#   scripts/smoke/shaping.sh [target folder]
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
import os, signal, socket, struct, sys, time

pid, clock = int(sys.argv[1]), time.monotonic
SO_TIMESTAMPNS = 35
wire = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
wire.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1 << 22)
wire.setsockopt(socket.SOL_SOCKET, SO_TIMESTAMPNS, 1)
wire.bind(("v1", 0))
wire.settimeout(0.05)


def frame():
    """The next AAF frame's time in ns, sequence number and octets, or None."""
    try:
        data, extra, _, _ = wire.recvmsg(2048, 256)
    except socket.timeout:
        return None
    # The kernel may have taken the VLAN tag off.
    at = 18 if data[12:14] == b"\x81\x00" else 14
    if data[at - 2 : at] != b"\x22\xf0" or data[at] != 0x02:
        return None
    seconds, nanos = struct.unpack("qq", extra[0][2])
    return seconds * 10**9 + nanos, data[at + 2], len(data) - at


def hold(length):
    """Stops the talker's program for `length` seconds."""
    until = clock() + length
    os.kill(pid, signal.SIGSTOP)
    while clock() < until:
        pass
    os.kill(pid, signal.SIGCONT)


def phase(length, count):
    """`count` stops of `length`, 0.3 s apart: how far ahead of the
    reserved rate frames went, in us, and how many were left out."""
    frames, stops, after = [], 0, clock() + 0.3
    while stops < count or clock() < after:
        got = frame()
        if got:
            frames.append(got)
        if stops < count and clock() >= after:
            hold(length)
            stops, after = stops + 1, clock() + 0.3
    octets = max(size for _, _, size in frames)
    reserved = max(octets + 22, 68) + 21
    slot = 125_000 * (reserved - 1) / reserved
    latest, ahead, left_out, before = None, 0, 0, None
    for place, (at, sequence, _) in enumerate(frames):
        if before is not None:
            left_out += (sequence - before - 1) % 256
        before = sequence
        behind = at - place * slot
        latest = behind if latest is None else max(latest, behind)
        ahead = max(ahead, latest - behind)
    print(
        f"{count} stops of {length * 1000:.0f} ms: {len(frames)} frames, at most "
        f"{ahead / 1000:.0f} us ahead of the reserved rate, {left_out} left out"
    )
    return ahead / 1000, left_out


start, seen = clock(), 0
while seen < 8000:
    seen += frame() is not None
    if clock() - start > 40:
        sys.exit(f"FAIL: no steady stream in 40 s: {seen} frames")
short, long = phase(0.001, 30), phase(0.003, 20)
if max(short[0], long[0]) > 200:
    sys.exit("FAIL: frames went out faster than the stream reserves")
if short[1]:
    sys.exit("FAIL: a 1 ms delay lost frames")
if not long[1]:
    sys.exit("FAIL: a 3 ms delay left no frame out, so it tested nothing")
EOF

"$bin" --interface v0 >"$work/v0.log" 2>&1 &
first=$!
"$bin" --interface v1 >"$work/v1.log" 2>&1 &
second=$!
"$target/examples/fake_gptpd" /run/gptpd v0 v1 &
gptpd=$!
python3 -I "$work/capture.py" "$first"
failed=$?
kill "$first" "$second" "$gptpd"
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
echo "ok: after each delay the stream's frames went no faster than it reserves"
