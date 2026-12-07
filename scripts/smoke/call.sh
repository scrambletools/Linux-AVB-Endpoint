#!/bin/sh
# Smoke test, no root needed: an entity taking calls. In a user and
# network namespace, a daemon on one end of a veth pair with an entity
# whose `call` names it and the app to wake, and a caller's controller on
# the other end (examples/call_ring). The caller probes until the entity
# answers with its name, then until it says its app is open, as a stub
# busctl says the bus name has an owner; rings it, rings the same call
# again, rings a new call at once, sends Ringing and rings with a bad
# name, checking each answer. The script checks the ring woke the app
# once, asking for its "avb-call" action with the call. Then the entity's
# call output, one of the "Call" streams set_call writes, is muted in the
# file, and its call input given a least delay, each of which the daemon
# takes in place, the entity going on. Unmuted again, the output is muted
# by the daemon itself, in place and in the file, once the stub says the
# app's bus name has no owner, as when the app dies mid-call, and once
# more where the stub hangs, as a bus that doesn't answer. Then `call` is
# taken out of the file, and the caller probes until the entity says it
# takes no calls.
#
#   scripts/smoke/call.sh [target folder]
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
# busctl says what it was asked, and whether the app's bus name has an
# owner as $work/owner says, or hangs where it says "hang". Anything else
# fails, as RealtimeKit, which
# avb-stream asks through it, would raise a stream thread over the
# computer's own audio.
echo "b true" >"$work/owner"
cat >"$work/stub/busctl" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >>$work/busctl.log
case "\$*" in
*NameHasOwner*) [ "\$(cat $work/owner)" = hang ] && exec sleep 30; cat $work/owner ;;
*ActivateAction*) ;;
*) exit 1 ;;
esac
EOF
chmod +x "$work/stub/busctl"
cp "$root"/packaging/linux/models/* "$work/data/avb-endpointd/models/"
mount -t sysfs sysfs /sys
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
callee=$(entity v1 1)
controller=$(entity v0 252)
caller_mac=$(tr -d ':' </sys/class/net/v0/address)
config=$work/config/avb-endpointd/v1.toml

cat >"$config" <<EOF
destinations = "pinned"

[[endpoint]]
instance = 1
model = "avb-endpointd"
name = "Callee"
call = { name = "Smoke desk", wake = "dbus:run.plaa" }

[[endpoint.stream]]
direction = "out"
name = "Call"
channels = 2
audio = "default"
call = true

[[endpoint.stream]]
direction = "in"
name = "Call"
channels = 2
audio = "default"
call = true
EOF

"$target/examples/fake_gptpd" /run/gptpd v1 &
gptpd=$!
"$bin" --interface v1 >"$work/v1.log" 2>&1 &
daemon=$!

"$target/examples/call_ring" v0 "$callee" "$controller" ring "Smoke desk" >"$work/check.log" 2>&1
failed=$?

# The ring woke the app, once, with the call.
parameter="v1:${controller#0x}:5a5a000000000001:$caller_mac:Smoke caller: one"
woke=$(grep -c -F -- "ActivateAction sava{sv} avb-call 1 s $parameter 0" "$work/busctl.log")
if [ "$woke" != 1 ]; then
    echo "FAIL: the ring did not ask for avb-call once with \"$parameter\":"
    cat "$work/busctl.log"
    failed=1
fi
if [ "$(grep -c -F "avb-call" "$work/busctl.log")" != 1 ]; then
    echo "FAIL: more than one call woke the app:"
    grep -F "avb-call" "$work/busctl.log"
    failed=1
fi
if ! grep -q -- '^--user --timeout=5 -- call run.plaa /run/plaa ' "$work/busctl.log"; then
    echo "FAIL: busctl's options did not end before the call"
    failed=1
fi
if ! grep -qF "Callee: call 5a5a000000000001 rings from \"Smoke caller: one\"" "$work/v1.log"; then
    echo "FAIL: v1's log does not say the call rang"
    failed=1
fi

# The call output muted in place: the daemon says so, the status shows
# it, and the entity goes on rather than starting again.
if [ "$failed" -eq 0 ]; then
    python3 -I "$here/mute-call.py" "$config"
    for i in $(seq 1 20); do
        grep -qF "Callee Call: muted" "$work/v1.log" && break
        sleep 0.25
    done
    if ! grep -qF "Callee Call: muted" "$work/v1.log"; then
        echo "FAIL: v1's log does not say the call output is muted"
        failed=1
    fi
    # The status is written every 2 s.
    for i in $(seq 1 20); do
        grep -q '^muted = true' "$work/run/avb-endpointd/v1.toml" 2>/dev/null && break
        sleep 0.25
    done
    if ! grep -q '^muted = true' "$work/run/avb-endpointd/v1.toml" 2>/dev/null; then
        echo "FAIL: v1's status does not show the call output muted"
        failed=1
    fi
    if [ "$(grep -c "entity Callee as" "$work/v1.log")" != 1 ]; then
        echo "FAIL: muting started the entity again:"
        grep "entity Callee as" "$work/v1.log"
        failed=1
    fi
fi

# The call input's least delay in place, as an app keeping the call's
# sound with its pictures sets it: the daemon says so, and the entity goes
# on rather than starting again.
if [ "$failed" -eq 0 ]; then
    python3 -I "$here/least-call.py" "$config" 40000000
    for i in $(seq 1 20); do
        grep -qF "Callee Call: plays at least 40.0 ms after presentation" "$work/v1.log" && break
        sleep 0.25
    done
    if ! grep -qF "Callee Call: plays at least 40.0 ms after presentation" "$work/v1.log"; then
        echo "FAIL: v1's log does not say the call input takes its least delay"
        failed=1
    fi
    if [ "$(grep -c "entity Callee as" "$work/v1.log")" != 1 ]; then
        echo "FAIL: a least delay started the entity again:"
        grep "entity Callee as" "$work/v1.log"
        failed=1
    fi
fi

# The app gone mid-call: unmuted in the file, the output is muted again by
# the daemon once the bus says the app's name has no owner, in place and
# in the file.
if [ "$failed" -eq 0 ]; then
    sed '/^muted = true$/d' "$config" >"$config.new" && mv "$config.new" "$config"
    for i in $(seq 1 20); do
        grep -qF "Callee Call: unmuted" "$work/v1.log" && break
        sleep 0.25
    done
    if ! grep -qF "Callee Call: unmuted" "$work/v1.log"; then
        echo "FAIL: v1's log does not say the call output is unmuted"
        failed=1
    fi
    echo "b false" >"$work/owner"
    # Two answers 2 s apart after the next look.
    for i in $(seq 1 48); do
        grep -qF "Callee Call: muted, dbus:run.plaa has no owner" "$work/v1.log" && break
        sleep 0.25
    done
    if ! grep -qF "Callee Call: muted, dbus:run.plaa has no owner" "$work/v1.log"; then
        echo "FAIL: v1's log does not say the daemon muted the call output"
        failed=1
    fi
    if ! grep -q '^muted = true$' "$config"; then
        echo "FAIL: the daemon did not write the call output muted into the file"
        failed=1
    fi
    if [ "$(grep -c "entity Callee as" "$work/v1.log")" != 1 ]; then
        echo "FAIL: the daemon's mute started the entity again:"
        grep "entity Callee as" "$work/v1.log"
        failed=1
    fi
fi

# The bus hanging mid-call: unmuted in the file again, the output is
# muted again by the daemon once a check goes unanswered past two looks.
if [ "$failed" -eq 0 ]; then
    echo hang >"$work/owner"
    sed '/^muted = true$/d' "$config" >"$config.new" && mv "$config.new" "$config"
    for i in $(seq 1 20); do
        [ "$(grep -cF "Callee Call: unmuted" "$work/v1.log")" = 2 ] && break
        sleep 0.25
    done
    if [ "$(grep -cF "Callee Call: unmuted" "$work/v1.log")" != 2 ]; then
        echo "FAIL: v1's log does not say the call output is unmuted again"
        failed=1
    fi
    # A look to begin, one finding the check overdue, one more after it.
    said="Callee Call: muted, the session bus didn't answer whether dbus:run.plaa has an owner"
    for i in $(seq 1 48); do
        grep -qF "$said" "$work/v1.log" && break
        sleep 0.25
    done
    if ! grep -qF "$said" "$work/v1.log"; then
        echo "FAIL: v1's log does not say the daemon muted the call output for a bus that hangs"
        failed=1
    fi
    if ! grep -q '^muted = true$' "$config"; then
        echo "FAIL: the daemon did not write the call output muted into the file again"
        failed=1
    fi
    echo "b true" >"$work/owner"
fi

# Calls off, in place.
if [ "$failed" -eq 0 ]; then
    # As the daemon writes the file back, `call` is a table of its own;
    # as written above, an inline one. Either goes, the file replaced
    # whole; the call streams' own `call = true` stay.
    awk '/^call = \{/{next} /^\[endpoint\.call\]/{skip=1; next} skip && /^(\[|$)/{skip=0} !skip' \
        "$config" >"$config.new" && mv "$config.new" "$config"
    if grep -qE '^(call = \{|\[endpoint\.call\])' "$config"; then
        echo "FAIL: call is still in the file:"
        cat "$config"
        failed=1
    fi
    "$target/examples/call_ring" v0 "$callee" "$controller" off >>"$work/check.log" 2>&1 || failed=1
    if ! grep -qF "Callee: takes no calls" "$work/v1.log"; then
        echo "FAIL: v1's log does not say the entity takes no calls"
        failed=1
    fi
fi

kill "$daemon"
wait "$daemon"
kill "$gptpd"
cat "$work/check.log"
if [ "$failed" -ne 0 ]; then
    echo "== v1"
    cat "$work/v1.log"
    echo "== $config"
    cat "$config"
    exit 1
fi
echo "== v1's log"
grep -E 'call' "$work/v1.log"
echo "ok: an entity took calls: it answered Probe and Ring, woke its app once with the call,"
echo "ok: muted its call output and took its input's least delay in place, muted the output itself"
echo "ok: once its app left the bus and once the bus hung, and took no calls once the file said so"
