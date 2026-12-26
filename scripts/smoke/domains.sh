#!/bin/sh
# Smoke test, no root needed: SR class domains and VLANs (AVB Core 3.2,
# 3.3) on the wire. In a user and network namespace, a daemon on one end
# of a veth pair and a stand-in for a switch on the other. The daemon
# declares class A and B on their defaults; the switch then declares
# class A on priority 4 and VLAN 5, and the daemon's domain, talkers and
# frames must follow. The link goes down and comes up again, and all
# starts from the defaults. Every VLAN must be joined before the first
# frame on it, after the link comes up too, which an output with a
# listener here, needing no switch, tests; and the VLAN 7 a remote talker
# answers a probe with must be joined although it declares no stream. No
# PipeWire runs.
#
#   scripts/smoke/domains.sh [target folder]
#
# With SHAPER=1 it runs avb-shaper too, which must follow the priority.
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
mount -t tmpfs tmpfs /run
mkdir /run/gptpd
ip link add v0 numtxqueues 1 type veth peer name v1
ip link set v0 up && ip link set v1 up
export XDG_CONFIG_HOME=$work/config XDG_RUNTIME_DIR=$work/run XDG_DATA_HOME=$work/data
export DBUS_SESSION_BUS_ADDRESS=disabled:
export PATH=$work/stub:$PATH:/usr/sbin:/sbin

self=$(awk -F: '{ printf "0x%s%s%sff01%s%s%s\n", $1, $2, $3, $4, $5, $6 }' /sys/class/net/v0/address)
cat >"$work/config/avb-endpointd/v0.toml" <<EOF
destinations = "pinned"

[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Endpoint"

[[endpoint.stream]]
direction = "out"
name = "Remote"
channels = 2
audio = "silence"

[[endpoint.stream]]
direction = "out"
name = "Local"
channels = 2
audio = "silence"

[[endpoint.stream]]
direction = "in"
name = "Own"
channels = 2
audio = "discard"
bound = "$self:1"

[[endpoint.stream]]
direction = "in"
name = "Far"
channels = 2
audio = "discard"
bound = "0x02aabbfffe000001:0"
EOF
cat >"$work/switch.py" <<'EOF'
import socket, struct, subprocess, sys, time

clock = time.monotonic
MSRP, MVRP, AVTP = 0x22EA, 0x88F5, 0x22F0
MSRP_TO, MVRP_TO = b"\x01\x80\xc2\0\0\x0e", b"\x01\x80\xc2\0\0\x21"
AVDECC_TO = b"\x91\xe0\xf0\x01\0\0"
MAC = b"\x02\xaa\xbb\0\0\x01"
FAR, FAR_STREAM = b"\x02\xaa\xbb\xff\xfe\0\0\x01", b"\x02\xaa\xbb\0\0\x01\0\0"
A, B, A_ON_4 = (6, 3, 2), (5, 2, 2), (6, 4, 5)

wire = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
wire.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1 << 23)
wire.setsockopt(263, 8, 1)  # PACKET_AUXDATA, which has the tag
wire.bind(("v1", 0))
wire.settimeout(0.02)

start = clock()
errors = []
domains, vlans, talkers = {}, set(), {}  # as the daemon declares them
frames = {}  # by VLAN and priority: first and last seen, count
mine = {}  # the class A the switch declares, and whether it is ready
probes = 0


def fail(what):
    errors.append(what)
    print(f"FAIL: {clock() - start:.3f} s: {what}")


def note(what):
    print(f"{clock() - start:7.3f} s: {what}")


def send(to, ethertype, payload):
    try:
        wire.send((to + MAC + struct.pack("!H", ethertype) + payload).ljust(60, b"\0"))
    except OSError:
        pass


def attributes(ethertype, pdu):
    """Each value declared or left in an MRPDU: type, value, event."""
    at = 1
    while at + 2 <= len(pdu) and pdu[at : at + 2] != b"\0\0":
        kind, length = pdu[at], pdu[at + 1]
        at += 4 if ethertype == MSRP else 2
        while pdu[at : at + 2] != b"\0\0":
            count = struct.unpack_from("!H", pdu, at)[0] & 0x1FFF
            first = pdu[at + 2 : at + 2 + length]
            packed = pdu[at + 2 + length :]
            for i in range(count):
                yield kind, first, i, packed[i // 3] // (36, 6, 1)[i % 3] % 6
            at += 2 + length + (count + 2) // 3
            if ethertype == MSRP and kind == 3:
                at += (count + 3) // 4
        at += 2


def heard(ethertype, pdu):
    for kind, first, i, event in attributes(ethertype, pdu):
        declares, leaves = event in (0, 1, 3), event == 5
        if ethertype == MVRP:
            vlan = struct.unpack("!H", first)[0] + i
            if declares and vlan not in vlans:
                note(f"joined VLAN {vlan}")
                vlans.add(vlan)
            elif leaves:
                note(f"left VLAN {vlan}")
                vlans.discard(vlan)
        elif kind == 4:
            value = (first[0] + i, first[1] + i, struct.unpack("!H", first[2:])[0])
            if declares and domains.get(value[0]) != value:
                note(f"domain {value}")
                domains[value[0]] = value
        elif kind == 1:
            stream = int.from_bytes(first[:8], "big") + i
            value = (first[20] >> 5, struct.unpack_from("!H", first, 14)[0])
            if declares and talkers.get(stream) != value:
                note(f"talker {stream:#x} on priority {value[0]}, VLAN {value[1]}")
                talkers[stream] = value
                if value[1] not in vlans:
                    fail(f"a talker on VLAN {value[1]} before its join")
            elif leaves and talkers.pop(stream, None):
                note(f"talker {stream:#x} left")


def message(kind, value, packed):
    vector = struct.pack("!H", 1) + value + packed + b"\0\0"
    return bytes([kind, len(value)]) + struct.pack("!H", len(vector)) + vector


def declare():
    """What the switch declares, again: more often than it need."""
    if "domain" in mine:
        value = struct.pack("!BBH", *mine["domain"])
        send(MSRP_TO, MSRP, b"\0" + message(4, value, b"\x24") + b"\0\0")
    if mine.get("ready"):
        for stream in talkers:
            value = stream.to_bytes(8, "big")
            send(MSRP_TO, MSRP, b"\0" + message(3, value, b"\x24\x80") + b"\0\0")
    # The far talker is there, but declares no stream.
    adp = b"\xfa\0" + struct.pack("!H", 10 << 11 | 56) + FAR + b"\x02\xaa\xbb\0\0\0\0\x01"
    adp += struct.pack("!IHHHHII", 0x508, 1, 0x4001, 0, 0, 0, 1) + bytes(28)
    send(AVDECC_TO, AVTP, adp)


def avtp(pdu, tci):
    global probes
    if pdu[0] == 0xFC and pdu[1] & 15 == 0 and pdu[20:28] == FAR:
        probes += 1
        answer = bytearray(pdu[:56])
        answer[1] = 1
        answer[4:12] = FAR_STREAM
        answer[40:46] = b"\x91\xe0\xf0\0\xfe\x01"
        answer[46:48] = b"\0\x01"
        answer[52:54] = b"\0\x07"
        send(AVDECC_TO, AVTP, bytes(answer))
    if pdu[0] != 0x02:
        return
    tag = (tci >> 13, tci & 0xFFF)
    if tag not in frames:
        note(f"first frame on priority {tag[0]}, VLAN {tag[1]}")
        frames[tag] = [clock(), 0, 0, set()]
        if tag[1] not in vlans:
            fail(f"a frame on VLAN {tag[1]} before its join")
    frames[tag][1] = clock()
    frames[tag][2] += 1
    frames[tag][3].add(output(int.from_bytes(pdu[4:12], "big")))


def run(until, seconds, what):
    end, again = clock() + seconds, 0
    while clock() < end:
        if clock() > again:
            declare()
            again = clock() + 0.2
        try:
            frame, extra, _, _ = wire.recvmsg(2048, 256)
        except OSError:
            if until():
                return True
            continue
        if frame[6:12] != MAC:
            tci = 0
            for level, kind, data in extra:
                if level == 263 and kind == 8:
                    status, *_, vlan, _ = struct.unpack("=IIIHHHH", data[:20])
                    tci = vlan if status & 0x10 else 0
            at = 12
            if frame[12:14] == b"\x81\0":
                tci, at = struct.unpack_from("!H", frame, 14)[0], 16
            ethertype, pdu = struct.unpack_from("!H", frame, at)[0], frame[at + 2 :]
            if ethertype in (MSRP, MVRP):
                heard(ethertype, pdu)
            elif ethertype == AVTP:
                avtp(pdu, tci)
        if until():
            return True
    if what:
        # Nothing after it can go right.
        fail(f"{what}, after {seconds} s")
        sys.exit(1)
    return False


def output(stream):
    """Which output's a stream is, whichever of its stream IDs it has."""
    return stream & 0xFF3F


def endpoint():
    """The endpoint's two talkers, beside the default entity's."""
    return {output(stream): value for stream, value in talkers.items() if output(stream) in (0x100, 0x101)}


def both(tag):
    """Both outputs' frames, tagged so."""
    return lambda: tag in frames and {0x100, 0x101} <= frames[tag][3] and frames[tag][2] > 2000


def on_defaults(when):
    run(lambda: len(endpoint()) == 2, 15, f"{when}: no two talkers")
    if (domains.get(6), domains.get(5)) != (A, B):
        fail(f"{when}: the domains are {domains}")
    if set(endpoint().values()) != {(3, 2)}:
        fail(f"{when}: the talkers are {endpoint()}")
    # The one with a listener here needs no switch.
    run(lambda: (3, 2) in frames, 10, f"{when}: no frames for the listener here")


def on_4(when):
    note(f"the switch declares {A_ON_4}")
    changed = clock()
    mine["domain"] = A_ON_4
    run(lambda: list(endpoint().values()) == [(4, 5)] * 2, 10, f"{when}: no talkers on 4, 5")
    run(both((4, 5)), 5, f"{when}: no frames on 4, 5")
    if (domains.get(6), domains.get(5)) != (A_ON_4, B):
        fail(f"{when}: the domains are {domains}")
    if frames[3, 2][1] - changed > 0.3:
        fail(f"{when}: frames went on the old tag {frames[3, 2][1] - changed:.3f} s")


on_defaults("at the start")
mine["domain"], mine["ready"] = A, True
run(both((3, 2)), 5, "no frames on 3, 2")
run(lambda: 7 in vlans, 10, "VLAN 7, the far talker's, was not joined")
on_4("in place")

note("the link goes down")
subprocess.run(["ip", "link", "set", "v1", "down"], check=True)
run(lambda: False, 1.5, None)
domains.clear(), vlans.clear(), talkers.clear(), frames.clear(), mine.clear()
note("the link comes up")
subprocess.run(["ip", "link", "set", "v1", "up"], check=True)
on_defaults("with the link up again")
run(lambda: 7 in vlans, 5, "VLAN 7 was not joined again")
if frames[3, 2][3] != {0x101}:
    fail("the output with no listener sends")
mine["ready"] = True
on_4("again")
if not probes:
    fail("no probe came for the far talker")
sys.exit(bool(errors))
EOF

"$target/examples/fake_gptpd" /run/gptpd v0 &
gptpd=$!
if [ -n "${SHAPER:-}" ]; then
    PATH="$PATH:/usr/sbin:/sbin"
    tc qdisc replace dev v0 root fq_codel
    "$target/avb-shaper" v0 >"$work/shaper.log" 2>&1 &
    shaper=$!
fi
"$bin" --interface v0 >"$work/v0.log" 2>&1 &
daemon=$!
python3 -I "$work/switch.py"
failed=$?
kill "$daemon"
wait "$daemon"
kill "$gptpd"
if [ -n "${SHAPER:-}" ]; then
    kill "$shaper"
    cat "$work/shaper.log"
    grep -q "class A at .* on priority 4" "$work/shaper.log" || failed=1
fi
if [ "$failed" -ne 0 ]; then
    echo "== v0"
    cat "$work/v0.log"
    exit 1
fi
grep 'MSRP: ' "$work/v0.log"
echo "ok: the streams took the switch's priority and VLAN, each VLAN joined before its first frame"
