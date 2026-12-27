#!/bin/sh
# Smoke test, no root needed: that avb-shaper holds an SR class to what
# its streams reserve (AVB Core 3.4). In a user and network namespace, two
# daemons on the two ends of a veth pair, a stand-in for gptpd, and
# avb-shaper on the first's end: its three outputs, two of class A and
# one of class B, stream to the second's inputs. It checks that each
# class's rate is its streams' together, that their frames go through it
# and don't pile up, even beside other traffic, that a burst in a class
# leaves at that rate while other frames go at once, that the bands come
# back after something else replaces them, that too large a request is
# refused, and that the daemon and the service leave nothing behind as
# they stop. No PipeWire runs. It wants a computer that is not busy.
#
#   scripts/smoke/classes.sh [target folder]
#
# Needs unshare, ip, tc and python3. Build first, with
# `cargo build -p avb-endpointd --features daemon --bin avb-endpointd
# --examples` and `cargo build -p avb-shaper`.
set -u
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

if [ "${1:-}" != "--inside" ]; then
    target=$(cd "${1:-$root/target/debug}" && pwd) || exit 1
    unshare -rnm sh "$0" --inside "$target"
    exit $?
fi

target=$2
bin=$target/avb-endpointd
shaper=$target/avb-shaper
mount -t tmpfs tmpfs /mnt || exit 1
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
export PATH="$work/stub:$PATH:/usr/sbin:/sbin"
ip link add v0 numtxqueues 1 type veth peer name v1 || exit 1
# A namespace may not pin frames to one of several queues, so those are only laid out.
ip link add several numtxqueues 4 type veth peer name other || exit 1
# The queues as avb-link@ sets them.
tc qdisc replace dev v0 root fq_codel
tc qdisc replace dev several root handle 1: mq
tc qdisc replace dev several parent 1:1 fq_codel
for link in v0 v1 several other; do ip link set "$link" up; done
export XDG_CONFIG_HOME=$work/config XDG_RUNTIME_DIR=$work/run XDG_DATA_HOME=$work/data
export DBUS_SESSION_BUS_ADDRESS=disabled:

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

[[endpoint.stream]]
direction = "out"
name = "Second"
channels = 8
audio = "silence"

[[endpoint.stream]]
direction = "out"
name = "Class B"
channels = 2
audio = "silence"
format = "0x020502200080c000"
class = "B"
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

[[endpoint.stream]]
direction = "in"
name = "Second"
channels = 8
audio = "discard"
bound = "$talker:1"

[[endpoint.stream]]
direction = "in"
name = "Class B"
channels = 2
audio = "discard"
format = "0x020502200080c000"
bound = "$talker:2"
EOF
cat >"$work/check.py" <<'EOF'
import os, re, signal, socket, struct, subprocess, sys, time

daemon, clock = int(sys.argv[1]), time.monotonic
SO_TIMESTAMPNS = 35
# A veth's, in octets a second.
LINK = 1_250_000_000
COUNT, MARK = 40, 0x7E


def tc(*words):
    return subprocess.run(("tc",) + words, capture_output=True, text=True, check=True).stdout


def rate(name):
    """What a class's shaper gains, in bits a second."""
    found = re.search(rf"class htb a0b{name}:1 root .* rate (\d+)([KM]?)bit ", tc("class", "show", "dev", "v0"))
    return int(found[1]) * {"": 1, "K": 10**3, "M": 10**6}[found[2]] if found else None


def filters():
    if "prio a0b0:" not in tc("qdisc", "show", "dev", "v0"):
        return []
    return re.findall(r"match ([0-9a-f]{8})/e000ffff", tc("filter", "show", "dev", "v0", "parent", "a0b0:"))


def band(name, line):
    shown = tc("-s", "qdisc", "show", "dev", "v0")
    return int(re.search(rf"qdisc htb a0b{name}:.*\n{line}", shown)[1])


def sent(name):
    return band(name, r" Sent \d+ bytes (\d+) pkt")


def waiting():
    """The frames class A holds, and class B."""
    return [band(name, r".*\n backlog \S+ (\d+)p") for name in (1, 2)]


def settled():
    """What each class usually holds."""
    return [sorted(held)[10] for held in zip(*(waiting() for _ in range(21)))]


def until(what, check, most):
    end = clock() + most
    while clock() < end:
        if check():
            return
        time.sleep(0.1)
    sys.exit(f"FAIL: {what}\n" + tc("-s", "qdisc", "show", "dev", "v0"))


def reserved(channels, samples, frames):
    """A 48 kHz stream's bits a second on the wire, 32-bit samples."""
    octets = 24 + samples * 4 * channels
    return (max(octets + 22, 68) + 21) * 8 * frames


def frame(priority):
    tag = struct.pack("!HHH", 0x8100, priority << 13 | 2, 0x22F0)
    return b"\x91\xe0\xf0\0\xfe\1" + b"\2\0\0\0\0\1" + tag + bytes([MARK]) + bytes(1199)


def burst(priority):
    """How long COUNT frames handed over at once take to leave, in ms."""
    wire = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
    wire.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1 << 23)
    wire.setsockopt(socket.SOL_SOCKET, SO_TIMESTAMPNS, 1)
    wire.bind(("v1", 0))
    wire.settimeout(0.3)
    out = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, 0)
    out.bind(("v0", 0x22F0))
    for _ in range(COUNT):
        out.send(frame(priority))
    times, end = [], clock() + 3
    while len(times) < COUNT and clock() < end:
        try:
            data, extra, _, _ = wire.recvmsg(2048, 256)
        except socket.timeout:
            break
        # The kernel may have taken the VLAN tag off.
        at = 18 if data[12:14] == b"\x81\x00" else 14
        if data[at] == MARK:
            seconds, nanos = struct.unpack("qq", extra[0][2])
            times.append(seconds * 10**9 + nanos)
    if len(times) != COUNT:
        sys.exit(f"FAIL: {len(times)} of {COUNT} frames arrived")
    return (times[-1] - times[0]) / 1e6


a = reserved(2, 6, 8000) + reserved(8, 6, 8000)
b = reserved(2, 12, 4000)
shaped = lambda: (rate(1), rate(2)) == (a, b) and filters() == ["600022f0", "400022f0"]
until(f"the classes are not at {a} and {b} bits a second", shaped, 40)
print(f"class A is at {a // 1000} kbit/s for two streams, class B at {b // 1000} for one")

before, start = [sent(1), sent(2)], clock()
time.sleep(1)
through = [(sent(name) - was) / (clock() - start) for name, was in zip((1, 2), before)]
print("{:.0f} and {:.0f} frames a second go through them".format(*through))
if not (15500 < through[0] < 16500 and 3800 < through[1] < 4200):
    sys.exit("FAIL: the streams' frames don't go through their class's shaper")


def catches_up(what):
    left = settled()
    print(f"{what} {left[0]} frames of class A wait and {left[1]} of class B")
    if max(left) > 3:
        sys.exit("FAIL: a class does not keep up")


hold = clock() + 0.001
os.kill(daemon, signal.SIGSTOP)
while clock() < hold:
    pass
os.kill(daemon, signal.SIGCONT)
time.sleep(1)
catches_up("a second after a 1 ms stop")

# Other traffic must not slow the classes.
other = """
import socket, time
out = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, 0)
out.bind(("v0", 0x88B5))
frame, sent, end = b"\\2" + bytes(5) + b"\\2" + bytes(5) + b"\\x88\\xb5" + bytes(50), 0, time.monotonic() + 5
while time.monotonic() < end:
    for _ in range(100):
        out.send(frame)
    sent += 100
print(sent // 5)
"""
beside = subprocess.Popen((sys.executable, "-I", "-c", other), stdout=subprocess.PIPE, text=True)
time.sleep(4)
catches_up("beside other traffic")
rate_beside = int(beside.communicate()[0])
print(f"the other traffic was {rate_beside} frames a second")
if rate_beside < 20000:
    sys.exit("FAIL: too little other traffic to tell")

os.kill(daemon, signal.SIGSTOP)
took = burst(3)
os.kill(daemon, signal.SIGCONT)
least = (COUNT - 1) * (len(frame(3)) + 24) * 8 * 1000 / a
print(f"{COUNT} frames at once in class A took {took:.1f} ms; at its rate they take {least:.1f} ms")
if not 0.95 * least < took < 1.3 * least:
    sys.exit("FAIL: class A does not leave at its rate")
rest = burst(0)
print(f"as many outside the classes took {rest:.2f} ms")
if rest > least / 4:
    sys.exit("FAIL: frames outside the classes were held")

tc("qdisc", "replace", "dev", "v0", "root", "fq_codel")
until("the bands did not come back", shaped, 12)
print("the bands came back after another queue replaced them")

os.kill(daemon, signal.SIGTERM)
until("a class stayed shaped after the daemon", lambda: filters() == [], 15)
print("no class is shaped after the daemon stops")

service = socket.socket(socket.AF_UNIX)
service.connect("/run/avb-shaper/v0/socket")
answers = service.makefile()
for line, wanted in (
    (f"5:{LINK * 76 // 100}:1000 2:0:0", "refused "),
    ("5:1000000:1000 2:2000000:1000", "ok"),
    ("5:1000000:1000 5:2000000:1000", "refused "),
    ("4:1000000:1000 2:2000000:1000", "ok"),
    ("rubbish", "refused "),
):
    service.sendall(line.encode() + b"\n")
    answer = answers.readline()
    if not answer.startswith(wanted):
        sys.exit(f"FAIL: {line!r} was answered {answer!r}")
    tags = [f"{int(line[0]) << 5:02x}0022f0", "400022f0"] if wanted == "ok" else []
    if filters() != tags:
        sys.exit(f"FAIL: after {line!r} the filters are {filters()}")
several = socket.socket(socket.AF_UNIX)
several.connect("/run/avb-shaper/several/socket")
several.sendall(b"3:1000000:1000 2:0:0\n")
if several.makefile().readline() != "ok\n" or "prio a0b0: parent 1:1 " not in tc("qdisc", "show", "dev", "several"):
    sys.exit("FAIL: no bands on the first of several queues")
print("past 75% of the link, or with both classes on one priority, it refuses")
EOF

"$shaper" v0 >"$work/shaper.log" 2>&1 &
service=$!
"$shaper" several >"$work/several.log" 2>&1 &
several=$!
"$target/examples/fake_gptpd" /run/gptpd v0 v1 &
gptpd=$!
"$bin" --interface v0 >"$work/v0.log" 2>&1 &
first=$!
"$bin" --interface v1 >"$work/v1.log" 2>&1 &
second=$!
python3 -I "$work/check.py" "$first"
failed=$?
kill "$first" "$second" "$gptpd" "$service" "$several" 2>/dev/null
wait "$first"
wait "$second"
wait "$service"
"$shaper" --remove v0 || failed=1
"$shaper" --remove several || failed=1
{ tc qdisc show dev v0 | grep -q "^qdisc fq_codel .* root " &&
    tc qdisc show dev several | grep -q "^qdisc fq_codel .* parent 1:1 "; } || {
    echo "FAIL: the service left its bands behind"
    failed=1
}
if [ "$failed" -ne 0 ]; then
    for log in shaper several v0 v1; do
        echo "== $log"
        cat "$work/$log.log"
    done
    exit 1
fi
cat "$work/shaper.log"
grep avb-shaper "$work/v0.log"
echo "ok: the classes went at what their streams reserve, and nothing stayed behind"
